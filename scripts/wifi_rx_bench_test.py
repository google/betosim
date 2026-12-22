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

"""Unit tests for scripts/wifi_rx_bench.py."""

from __future__ import annotations

import contextlib
import io
import os
from pathlib import Path
import platform
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import wifi_rx_bench as bench

_SCRIPT = str(Path(bench.__file__).absolute())
_ROW = bench.MetricRow


def _run_cli(
    *args: str, env: dict[str, str] | None = None
) -> subprocess.CompletedProcess[str]:
  run_env = dict(os.environ if env is None else env)
  # rules_python script bootstrap sets PYTHONSAFEPATH=1 without PYTHONPATH.
  script_dir = str(Path(_SCRIPT).parent)
  existing = run_env.get("PYTHONPATH")
  run_env["PYTHONPATH"] = (
      f"{script_dir}{os.pathsep}{existing}" if existing else script_dir
  )
  cmd = [sys.executable, _SCRIPT, *args]
  return subprocess.run(
      cmd, capture_output=True, text=True, check=False, env=run_env
  )


def _make_bazel_config(
    binary: Path = Path("/fake/bazel"),
    output_base: Path = Path("/fake/out"),
    build_configs: tuple[str, ...] = ("--config=release",),
    jobs: int | None = None,
) -> bench.BazelConfig:
  return bench.BazelConfig(
      binary=binary,
      startup_opts=(f"--output_base={output_base}",),
      build_configs=build_configs,
      env={"PATH": os.environ.get("PATH", "")},
      jobs=jobs,
  )


@contextlib.contextmanager
def _patch_orchestration(fake_build, fake_run=None):
  wt_fx = lambda _r, w, _c, *, in_tree=False: contextlib.nullcontext(w / "wt")
  with contextlib.ExitStack() as s:
    p = lambda attr, **kw: s.enter_context(
        mock.patch.object(bench, attr, autospec=True, **kw)
    )
    p("_resolve_commit", return_value="abc123")
    p("_detached_worktree", side_effect=wt_fx)
    p("build_benchmark_binary", side_effect=fake_build)
    s.enter_context(
        mock.patch.object(
            bench.utils,
            "get_bazel_path",
            autospec=True,
            return_value=Path("/fake/bazel"),
        )
    )
    s.enter_context(
        mock.patch.object(
            bench.utils,
            "get_bazel_build_configs",
            autospec=True,
            return_value=["--config=standalone", "--config=release"],
        )
    )
    shutdown = p("_shutdown_bazel")
    if fake_run is not None:
      p("run_benchmark_arm", side_effect=fake_run)
    yield shutdown


class ExactWilcoxonTest(unittest.TestCase):

  def test_identical_series_returns_one(self):
    p = bench.exact_wilcoxon_two_sided([5.0, 6.0], [5.0, 6.0])
    self.assertEqual(p, 1.0)

  def test_unanimous_six_pair_shift_exact_pvalue(self):
    b = [10.0, 11.0, 12.0, 13.0, 14.0, 15.0]
    c = [9.0, 9.5, 10.0, 10.5, 11.0, 11.5]
    p = bench.exact_wilcoxon_two_sided(b, c)
    self.assertAlmostEqual(p, 2.0 / 64.0, places=12)

  def test_tied_absolute_differences_use_midranks(self):
    # Diffs [+1.05,+1.05,+1.05,-1.05] with float noise => mid-rank 2.5 -> 0.625.
    base = [2000.10, 2002.15, 2004.20, 2006.25]
    cand = [2001.15, 2003.20, 2005.25, 2005.20]
    p = bench.exact_wilcoxon_two_sided(base, cand)
    self.assertAlmostEqual(p, 0.625, places=12)

  def test_mismatched_lengths_raises(self):
    with self.assertRaisesRegex(ValueError, "lengths differ"):
      bench.exact_wilcoxon_two_sided([1.0], [1.0, 2.0])


class HolmBonferroniTest(unittest.TestCase):

  def test_empty_input(self):
    self.assertEqual(bench.holm_bonferroni([]), [])

  def test_step_down_monotonicity(self):
    got = bench.holm_bonferroni([0.012, 0.60, 0.005, 0.011])
    for actual, want in zip(got, [0.033, 0.60, 0.020, 0.033]):
      self.assertAlmostEqual(actual, want, places=12)

  def test_clamps_adjusted_values_at_one(self):
    self.assertEqual(bench.holm_bonferroni([0.6, 0.8]), [1.0, 1.0])


class ParsingAndSummaryTest(unittest.TestCase):

  def _three_arm_tsv(self, tmp: str) -> Path:
    path = Path(tmp) / "sample.tsv"
    lines = []
    for r in range(1, 9):
      for arm, base in (("head", 2000), ("ps8", 2800), ("ps9", 2050)):
        lines.append(f"{r}\t{arm}\topen_64b\tns_per_pkt\t{base + r:.2f}")
    path.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return path

  def test_interleaved_arm_order_alternates_by_round_parity(self):
    self.assertEqual(bench.interleaved_arm_order(1, "a", "b"), ("a", "b"))
    self.assertEqual(bench.interleaved_arm_order(2, "a", "b"), ("b", "a"))

  def test_parse_metric_lines_extracts_prefixed_and_clean_rows(self):
    out = "run 1\nMETRIC\topen_64b\tns\t2100.5\npre METRIC\tdl\tkops\t360.25\n"
    r1 = _ROW(2, "cand", "open_64b", "ns", 2100.5)
    r2 = _ROW(2, "cand", "dl", "kops", 360.25)
    self.assertEqual(bench.parse_metric_lines(out, 2, "cand"), [r1, r2])

  def test_parse_tsv_rejects_non_finite_value(self):
    with tempfile.TemporaryDirectory() as tmp:
      p = Path(tmp) / "bad.tsv"
      data = "round\tarm\tmetric\tunit\tvalue\n1\tb\tm\tns\tnan\n"
      p.write_text(data, encoding="utf-8")
      with self.assertRaisesRegex(ValueError, "non-finite"):
        bench.parse_tsv(p)

  def test_summarize_rows_win_direction_and_holm_significance(self):
    rows = []
    for r in range(1, 7):
      rows.extend([
          _ROW(r, "base", "wpa2_64b", "ns_per_pkt", 4000.0 + r),
          _ROW(r, "cand", "wpa2_64b", "ns_per_pkt", 3000.0 + r),
          _ROW(r, "base", "dl_kops", "kops", 300.0 + r),
          _ROW(r, "cand", "dl_kops", "kops", 400.0 + r),
      ])
    b_lbl, c_lbl, (lat, tput) = bench.summarize_rows(rows)
    got = (b_lbl, c_lbl, lat.cand_wins, tput.cand_wins)
    self.assertEqual(got, ("base", "cand", 6, 6))
    self.assertLess(lat.delta_pct, 0.0)
    self.assertGreater(tput.delta_pct, 0.0)
    self.assertAlmostEqual(lat.holm_p, 4.0 / 64.0, places=12)
    self.assertFalse(lat.significant)

  def test_stats_only_cli_rejects_three_arms_without_explicit_labels(self):
    with tempfile.TemporaryDirectory() as tmp:
      proc = _run_cli("--stats-only", str(self._three_arm_tsv(tmp)))
      self.assertNotEqual(proc.returncode, 0)
      self.assertIn("Expected exactly 2 arms", proc.stderr)

  def test_stats_only_cli_prints_summary_for_explicit_two_arms(self):
    with tempfile.TemporaryDirectory() as tmp:
      cli = ["--stats-only", str(self._three_arm_tsv(tmp)), "--baseline-label"]
      proc = _run_cli(*cli, "ps8", "--candidate-label", "ps9")
      self.assertEqual(proc.returncode, 0, proc.stderr)
      for token in ("8/8 wins", "p_holm=", "[SIGNIFICANT]"):
        self.assertIn(token, proc.stdout)


class OrchestrationAndCleanupTest(unittest.TestCase):

  def test_extract_test_executable_resolves_relative_to_exec_root(self):
    exec_root = Path("/var/tmp/out/execroot/_main")
    rel = "bazel-out/k8-opt/bin/src/wifi-actor/test-98765/integration-test"
    got = bench.extract_test_executable(f"\n{rel}\n", exec_root)
    self.assertEqual(got, exec_root / rel)

  def test_extract_test_executable_rejects_non_single_output(self):
    for stdout in ("", "   \n", "bazel-out/a\nbazel-out/b\n"):
      with self.subTest(stdout=stdout):
        with self.assertRaisesRegex(RuntimeError, "Expected 1 executable"):
          bench.extract_test_executable(stdout, Path("/exec"))

  def test_bazel_startup_options_replaces_output_base_keeps_install_base(self):
    with tempfile.TemporaryDirectory() as tmp:
      tmp_path = Path(tmp)
      out_base = tmp_path / "bench_out"
      with mock.patch.dict(os.environ, {"TMPDIR": str(tmp_path)}, clear=False):
        opts = bench._bazel_startup_options(out_base)
    self.assertEqual(
        opts,
        (
            f"--output_base={out_base}",
            f"--install_base={tmp_path / 'install'}",
        ),
    )

  def test_detached_worktree_removes_worktree_on_exception(self):
    calls: list[list[str]] = []

    def fake_run(cmd, **_kwargs):
      calls.append(cmd)
      return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

    with tempfile.TemporaryDirectory() as tmp:
      repo, work = Path(tmp) / "repo", Path(tmp) / "work"
      repo.mkdir()
      work.mkdir()
      patch = mock.patch.object(
          bench.subprocess, "run", side_effect=fake_run, autospec=True
      )
      with patch, self.assertRaisesRegex(RuntimeError, "boom"):
        with bench._detached_worktree(repo, work, "deadbeef"):
          raise RuntimeError("boom")
    pfx = ["git", "-C", str(repo), "worktree"]
    self.assertEqual(calls[0][:5], [*pfx, "add"])
    self.assertEqual(calls[1][:5], [*pfx, "remove"])

  def test_detached_worktree_in_tree_uses_sibling_and_falls_back_on_remove(
      self,
  ):
    calls: list[list[str]] = []

    def fake_run(cmd, **_kwargs):
      calls.append(cmd)
      rc = 1 if cmd[3:5] == ["worktree", "remove"] else 0
      return subprocess.CompletedProcess(cmd, rc, stdout="", stderr="")

    with tempfile.TemporaryDirectory() as tmp:
      repo = Path(tmp) / "aosp" / "tools" / "netsim"
      work = Path(tmp) / "work"
      repo.mkdir(parents=True)
      work.mkdir()
      with mock.patch.object(
          bench.subprocess, "run", side_effect=fake_run, autospec=True
      ):
        with bench._detached_worktree(
            repo, work, "deadbeef", in_tree=True
        ) as wt_dir:
          self.assertEqual(wt_dir.parent, repo.parent)
          self.assertNotEqual(wt_dir, repo)
          ro_file = wt_dir / "locked"
          ro_file.write_text("x", encoding="utf-8")
          ro_file.chmod(stat.S_IRUSR)
      self.assertFalse(wt_dir.exists())
    self.assertEqual(calls[-1][3:5], ["worktree", "prune"])

  def test_detached_worktree_in_tree_removes_dir_when_add_fails(self):
    fail = subprocess.CompletedProcess(["git"], 128, stdout="", stderr="nope")
    with tempfile.TemporaryDirectory() as tmp:
      repo = Path(tmp) / "aosp" / "tools" / "netsim"
      work = Path(tmp) / "work"
      repo.mkdir(parents=True)
      work.mkdir()
      with (
          mock.patch.object(
              bench.subprocess, "run", return_value=fail, autospec=True
          ),
          self.assertRaisesRegex(RuntimeError, "nope"),
      ):
        with bench._detached_worktree(repo, work, "deadbeef", in_tree=True):
          pass
      self.assertEqual(list(repo.parent.iterdir()), [repo])

  @unittest.skipIf(os.name == "nt", "POSIX read-only dir and symlink semantics")
  def test_rmtree_readonly_preserves_symlink_target_permissions(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      outside = root / "outside.txt"
      outside.write_text("keep", encoding="utf-8")
      outside.chmod(0o444)
      outside_dir = root / "outside_dir"
      outside_dir.mkdir()
      outside_dir.chmod(0o555)
      tree = root / "bazel_output"
      sub = tree / "ro_dir"
      sub.mkdir(parents=True)
      inner = sub / "artifact"
      inner.write_text("bin", encoding="utf-8")
      inner.chmod(0o444)
      (sub / "ext_link").symlink_to(outside)
      (sub / "ext_dir").symlink_to(outside_dir)
      sub.chmod(0o555)
      try:
        bench._rmtree_readonly(tree)
        self.assertFalse(tree.exists())
        self.assertEqual(stat.S_IMODE(outside.stat().st_mode), 0o444)
        self.assertEqual(stat.S_IMODE(outside_dir.stat().st_mode), 0o555)
      finally:
        outside.chmod(0o644)
        outside_dir.chmod(0o755)

  def test_rmtree_readonly_skips_directory_junctions(self):
    with tempfile.TemporaryDirectory() as tmp:
      tree = Path(tmp) / "bazel_output"
      real, junc = tree / "real", tree / "junc"
      real.mkdir(parents=True)
      (junc / "nested").mkdir(parents=True)
      with (
          mock.patch.object(
              bench,
              "_is_junction",
              side_effect=lambda p: Path(p) == junc,
              autospec=True,
          ),
          mock.patch.object(
              bench, "_add_owner_mode", autospec=True
          ) as chmod_mock,
          mock.patch.object(Path, "rmdir", autospec=True) as rmdir_mock,
          mock.patch.object(bench.shutil, "rmtree", autospec=True),
          contextlib.redirect_stderr(io.StringIO()),
      ):
        bench._rmtree_readonly(tree)
      self.assertEqual(
          {call.args[0] for call in chmod_mock.call_args_list}, {tree, real}
      )
      rmdir_mock.assert_called_once_with(junc)

  def test_shutdown_bazel_warns_without_raising_on_failure(self):
    cases = (
        ("timeout", subprocess.TimeoutExpired(["bazel", "shutdown"], 60)),
        ("nonzero", [subprocess.CompletedProcess([], 1, "", "busy")]),
    )
    with tempfile.TemporaryDirectory() as tmp:
      out_base = Path(tmp) / "bazel_output"
      out_base.mkdir()
      cfg = _make_bazel_config(output_base=out_base)
      for name, effect in cases:
        with self.subTest(case=name):
          buf = io.StringIO()
          with (
              mock.patch.object(
                  bench, "_run", side_effect=effect, autospec=True
              ),
              contextlib.redirect_stderr(buf),
          ):
            bench._shutdown_bazel(cfg, Path(tmp), out_base)
          self.assertIn("bazel shutdown failed", buf.getvalue())

  def test_run_comparison_reuses_aa_build_frees_output_base_and_interleaves(
      self,
  ):
    built, order, out_bases, run_state = [], [], [], []

    def fake_build(_wt, commit, label, work_dir, _bazel):
      built.append(f"{label}:{commit}")
      out_base = work_dir / "bazel_output"
      out_base.mkdir(parents=True, exist_ok=True)
      (out_base / "obj").write_text("x", encoding="utf-8")
      out_bases.append(out_base)
      exe = work_dir / f"bench_{label}"
      exe.write_text("stub", encoding="utf-8")
      return exe

    def fake_run(_binary, round_num, arm, _args):
      run_state.append((out_bases[0].exists(), shutdown.call_count))
      order.append((round_num, arm))
      return [_ROW(round_num, arm, "open_64b", "ns", 2000.0)]

    with tempfile.TemporaryDirectory() as tmp:
      repo = Path(tmp) / "standalone" / "tools" / "netsim"
      repo.mkdir(parents=True)
      out_tsv = Path(tmp) / "aa.tsv"
      cli = [
          "--repo-dir",
          str(repo),
          "--rounds",
          "2",
          "--out-tsv",
          str(out_tsv),
      ]
      args = bench.build_parser().parse_args(cli)
      with _patch_orchestration(fake_build, fake_run) as shutdown:
        report = bench.run_comparison(args)
      self.assertEqual(built, ["baseline:abc123"])
      self.assertEqual(run_state, [(False, 1)] * 4)
      b, c = "baseline", "candidate"
      self.assertEqual(order, [(1, b), (1, c), (2, c), (2, b)])
      self.assertTrue(out_tsv.is_file())
      self.assertIn("Holm-Bonferroni significant", report)

  def test_run_comparison_shuts_down_and_cleans_output_base_on_failure(self):
    out_bases: list[Path] = []

    def failing_build(_wt, _commit, _label, work_dir, _bazel):
      out_base = work_dir / "bazel_output"
      out_base.mkdir(parents=True)
      ro_file = out_base / "ro"
      ro_file.write_text("x", encoding="utf-8")
      ro_file.chmod(stat.S_IRUSR)
      out_bases.append(out_base)
      raise RuntimeError("compile failed")

    with tempfile.TemporaryDirectory() as tmp:
      repo = Path(tmp) / "standalone" / "tools" / "netsim"
      repo.mkdir(parents=True)
      args = bench.build_parser().parse_args(
          ["--repo-dir", str(repo), "--rounds", "2"]
      )
      with (
          _patch_orchestration(failing_build) as shutdown,
          mock.patch.object(
              bench, "_rmtree_readonly", wraps=bench._rmtree_readonly
          ) as rmtree_spy,
          self.assertRaisesRegex(RuntimeError, "compile failed"),
      ):
        bench.run_comparison(args)
      shutdown.assert_called_once()
      rmtree_spy.assert_called_once_with(out_bases[0])
      self.assertFalse(out_bases[0].exists())

  def test_run_comparison_rejects_odd_rounds(self):
    args = bench.build_parser().parse_args(["--rounds", "1"])
    with self.assertRaisesRegex(ValueError, "must be even"):
      bench.run_comparison(args)

  def test_run_comparison_rejects_non_positive_bazel_jobs(self):
    args = bench.build_parser().parse_args(["--bazel-jobs", "0"])
    with self.assertRaisesRegex(ValueError, "--bazel-jobs must be >= 1"):
      bench.run_comparison(args)

  def test_run_comparison_rejects_buildbot_outside_in_tree(self):
    with tempfile.TemporaryDirectory() as tmp:
      repo = Path(tmp) / "standalone" / "tools" / "netsim"
      repo.mkdir(parents=True)
      args = bench.build_parser().parse_args(
          ["--repo-dir", str(repo), "--buildbot"]
      )
      with self.assertRaisesRegex(ValueError, "in-tree"):
        bench.run_comparison(args)

  def test_git_failure_raises_runtime_error_with_stderr(self):
    fail = subprocess.CompletedProcess(
        ["git"], 128, stdout="", stderr="bad rev"
    )
    err = self.assertRaisesRegex(RuntimeError, "bad rev")
    with mock.patch.object(bench.subprocess, "run", return_value=fail), err:
      bench._git(Path("/repo"), "checkout", "nope")

  def test_build_benchmark_binary_stages_writable_bazel_output(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      wt, work, exec_root = root / "wt", root / "work", root / "exec"
      wt.mkdir()
      rel = "bazel-out/k8-opt/bin/src/wifi-actor/test-42/integration-test"
      src_exe = exec_root / rel
      src_exe.parent.mkdir(parents=True)
      src_exe.write_text("elf", encoding="utf-8")
      src_exe.chmod(stat.S_IRUSR | stat.S_IXUSR)
      responses = [
          subprocess.CompletedProcess([], 0, stdout="", stderr=""),
          subprocess.CompletedProcess([], 0, stdout=f"{rel}\n", stderr=""),
          subprocess.CompletedProcess(
              [], 0, stdout=f"{exec_root}\n", stderr=""
          ),
      ]
      cfg = _make_bazel_config(
          output_base=work / "bazel_output",
          build_configs=("--config=release", "--config=ci"),
          jobs=None,
      )
      try:
        with (
            mock.patch.object(bench, "_git", autospec=True),
            mock.patch.object(
                bench, "_run", side_effect=responses, autospec=True
            ) as run_mock,
        ):
          dest = bench.build_benchmark_binary(wt, "deadbeef", "base", work, cfg)
        cmds = [call.args[0] for call in run_mock.call_args_list]
        subcmds = [
            next(arg for arg in cmd[1:] if not arg.startswith("-"))
            for cmd in cmds
        ]
        self.assertEqual(subcmds, ["build", "cquery", "info"])
        self.assertFalse(any(arg.startswith("--jobs=") for arg in cmds[0]))
        self.assertIn("--experimental_convenience_symlinks=ignore", cmds[0])
        self.assertIn("--config=ci", cmds[0])
        self.assertIn("--config=ci", cmds[1])
        self.assertIn("--config=ci", cmds[2])
        self.assertEqual(run_mock.call_args_list[0].kwargs["cwd"], wt)
        self.assertEqual(dest.read_text(encoding="utf-8"), "elf")
        self.assertTrue(dest.stat().st_mode & stat.S_IWUSR)
      finally:
        src_exe.chmod(stat.S_IRUSR | stat.S_IWUSR)

  def test_build_benchmark_binary_raises_on_bazel_failure(self):
    fail = subprocess.CompletedProcess([], 1, stdout="", stderr="no such pkg")
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      cfg = _make_bazel_config()
      with (
          mock.patch.object(bench, "_git", autospec=True),
          mock.patch.object(bench, "_run", return_value=fail, autospec=True),
          self.assertRaisesRegex(RuntimeError, r"(?s)bazel build.*no such pkg"),
      ):
        bench.build_benchmark_binary(
            root / "wt", "deadbeef", "cand", root / "work", cfg
        )

  def test_build_benchmark_binary_raises_when_output_missing(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      responses = [
          subprocess.CompletedProcess([], 0, stdout="", stderr=""),
          subprocess.CompletedProcess(
              [], 0, stdout="bazel-out/missing\n", stderr=""
          ),
          subprocess.CompletedProcess([], 0, stdout=f"{root}\n", stderr=""),
      ]
      with (
          mock.patch.object(bench, "_git", autospec=True),
          mock.patch.object(
              bench, "_run", side_effect=responses, autospec=True
          ),
          self.assertRaisesRegex(FileNotFoundError, "missing"),
      ):
        bench.build_benchmark_binary(
            root / "wt", "deadbeef", "base", root / "work", _make_bazel_config()
        )

  @unittest.skipIf(os.name == "nt", "Uses POSIX shell stub for fake bazel")
  def test_cli_runs_in_tree_ab_comparison_with_stub_bazel(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp).resolve()
      aosp = root / "aosp"
      repo = aosp / "tools" / "netsim"
      (aosp / "build" / "bazel" / "registry").mkdir(parents=True)
      repo.mkdir(parents=True)
      tmp_dir = root / "tmp"
      home_dir = root / "home"
      tmp_dir.mkdir()
      home_dir.mkdir()
      log_file = root / "bazel.log"
      out_tsv = root / "ab.tsv"

      env = {k: v for k, v in os.environ.items() if not k.startswith("GIT_")}
      env.update({
          "HOME": str(home_dir),
          "TMPDIR": str(tmp_dir),
          "GIT_CONFIG_NOSYSTEM": "1",
          "GIT_CONFIG_GLOBAL": os.devnull,
          "GIT_AUTHOR_NAME": "Test",
          "GIT_AUTHOR_EMAIL": "test@example.com",
          "GIT_COMMITTER_NAME": "Test",
          "GIT_COMMITTER_EMAIL": "test@example.com",
      })

      def git(*git_args: str) -> str:
        proc = subprocess.run(
            ["git", "-C", str(repo), *git_args],
            env=env,
            capture_output=True,
            text=True,
            check=True,
        )
        return proc.stdout.strip()

      git("init", "-q", "-b", "main")
      (repo / "val.txt").write_text("2000.0\n", encoding="utf-8")
      git("add", "val.txt")
      git("commit", "-q", "-m", "base")
      base_rev = git("rev-parse", "HEAD")
      (repo / "val.txt").write_text("1500.0\n", encoding="utf-8")
      git("add", "val.txt")
      git("commit", "-q", "-m", "cand")
      cand_rev = git("rev-parse", "HEAD")

      os_name = platform.system().lower()
      fake_bazel = aosp / "prebuilts" / "bazel" / f"{os_name}-x86_64" / "bazel"
      fake_bazel.parent.mkdir(parents=True)
      rel = "bazel-out/k8-opt/bin/src/wifi-actor/test-77/integration-test"
      fake_bazel.write_text(
          "#!/bin/sh\n"
          "set -eu\n"
          'out_base=""\n'
          'for arg in "$@"; do\n'
          '  case "$arg" in\n'
          '    --output_base=*) out_base="${arg#--output_base=}" ;;\n'
          "  esac\n"
          "done\n"
          f'printf \'%s|%s\\n\' "$PWD" "$*" >> "{log_file}"\n'
          'for arg in "$@"; do\n'
          '  case "$arg" in\n'
          "    build)\n"
          '      val="$(cat val.txt)"\n'
          f'      exe="$out_base/execroot/_main/{rel}"\n'
          '      mkdir -p "$(dirname "$exe")"\n'
          '      rm -f "$exe"\n'
          '      cat > "$exe" <<EOF\n'
          "#!/bin/sh\n"
          'test "\\$BENCH_ITERS" = "50"\n'
          "printf 'METRIC\\topen_64b\\tns_per_pkt\\t%s\\n' \"$val\"\n"
          "EOF\n"
          '      chmod 0555 "$exe"\n'
          "      exit 0 ;;\n"
          "    cquery)\n"
          f"      printf '%s\\n' '{rel}'\n"
          "      exit 0 ;;\n"
          "    info)\n"
          "      printf '%s\\n' \"$out_base/execroot/_main\"\n"
          "      exit 0 ;;\n"
          "    shutdown)\n"
          "      exit 0 ;;\n"
          "  esac\n"
          "done\n"
          "exit 2\n",
          encoding="utf-8",
      )
      fake_bazel.chmod(0o755)

      proc = _run_cli(
          f"--repo-dir={repo}",
          f"--base-rev={base_rev}",
          f"--cand-rev={cand_rev}",
          "--rounds=2",
          "--iters=50",
          "--buildbot",
          "--bazel-jobs=4",
          f"--out-tsv={out_tsv}",
          env=env,
      )
      self.assertEqual(proc.returncode, 0, proc.stderr)
      rows = bench.parse_tsv(out_tsv)
      self.assertEqual(
          [(r.round_num, r.arm, r.value) for r in rows],
          [
              (1, "baseline", 2000.0),
              (1, "candidate", 1500.0),
              (2, "candidate", 1500.0),
              (2, "baseline", 2000.0),
          ],
      )
      logged = log_file.read_text(encoding="utf-8").splitlines()
      build_lines = [line for line in logged if " build " in line]
      self.assertEqual(len(build_lines), 2)
      self.assertEqual(
          Path(build_lines[0].split("|", 1)[0]).parent, repo.parent
      )
      self.assertIn("--config=ci", build_lines[0])
      self.assertIn("--jobs=4", build_lines[0])
      self.assertTrue(logged[-1].endswith(" shutdown"))
      self.assertEqual(list(repo.parent.iterdir()), [repo])
      self.assertEqual(list(tmp_dir.glob("netsim_wifi_rx_bench_*")), [])


if __name__ == "__main__":
  unittest.main()
