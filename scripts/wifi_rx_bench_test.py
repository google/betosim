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
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import wifi_rx_bench as bench

_SCRIPT = str(Path(bench.__file__).resolve())
_ROW = bench.MetricRow


def _artifact_json(name: str, **kw: str) -> str:
  return json.dumps(
      {"reason": "compiler-artifact", "target": {"name": name}, **kw}
  )


def _run_cli(*args: str) -> subprocess.CompletedProcess[str]:
  cmd = [sys.executable, _SCRIPT, *args]
  return subprocess.run(cmd, capture_output=True, text=True, check=False)


@contextlib.contextmanager
def _patch_orchestration(fake_build, fake_run=None):
  wt_fx = lambda _r, w, _c: contextlib.nullcontext(w / "wt")
  with contextlib.ExitStack() as s:
    p = lambda attr, **kw: s.enter_context(mock.patch.object(bench, attr, **kw))
    p("_resolve_commit", return_value="abc123")
    p("_detached_worktree", side_effect=wt_fx)
    p("build_benchmark_binary", side_effect=fake_build)
    if fake_run is not None:
      p("run_benchmark_arm", side_effect=fake_run)
    yield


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

  def test_extract_test_executable_selects_integration_test(self):
    exe = "/var/tmp/integ-abc"
    lib_msg = _artifact_json("lib")
    tst_msg = _artifact_json("integration_test", executable=exe)
    out = f"Compiling\n{lib_msg}\n{tst_msg}"
    self.assertEqual(bench.extract_test_executable(out), Path(exe))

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

  def test_run_comparison_reuses_aa_build_frees_target_and_interleaves(self):
    built, order, targets = [], [], []

    def fake_build(_wt, commit, label, work_dir, _args):
      built.append(f"{label}:{commit}")
      target_dir = work_dir / "target"
      target_dir.mkdir(parents=True, exist_ok=True)
      (target_dir / "obj").write_text("x", encoding="utf-8")
      targets.append(target_dir)
      exe = work_dir / f"bench_{label}"
      exe.write_text("stub", encoding="utf-8")
      return exe, work_dir / f"libs_{commit}"

    def fake_run(_arm_paths, round_num, arm, _args):
      self.assertFalse(targets[0].exists())
      order.append((round_num, arm))
      return [_ROW(round_num, arm, "open_64b", "ns", 2000.0)]

    with tempfile.TemporaryDirectory() as tmp:
      out_tsv = Path(tmp) / "aa.tsv"
      cli = ["--repo-dir", tmp, "--rounds", "2", "--out-tsv", str(out_tsv)]
      args = bench.build_parser().parse_args(cli)
      with _patch_orchestration(fake_build, fake_run):
        report = bench.run_comparison(args)
      self.assertEqual(built, ["baseline:abc123"])
      b, c = "baseline", "candidate"
      self.assertEqual(order, [(1, b), (1, c), (2, c), (2, b)])
      self.assertTrue(out_tsv.is_file())
      self.assertIn("Holm-Bonferroni significant", report)

  def test_run_comparison_rejects_odd_rounds(self):
    args = bench.build_parser().parse_args(["--rounds", "1"])
    with self.assertRaisesRegex(ValueError, "must be even"):
      bench.run_comparison(args)

  def test_git_failure_raises_runtime_error_with_stderr(self):
    fail = subprocess.CompletedProcess(
        ["git"], 128, stdout="", stderr="bad rev"
    )
    err = self.assertRaisesRegex(RuntimeError, "bad rev")
    with mock.patch.object(bench.subprocess, "run", return_value=fail), err:
      bench._git(Path("/repo"), "checkout", "nope")

  def test_build_benchmark_binary_stages_lockfile_and_artifacts(self):
    with tempfile.TemporaryDirectory() as tmp:
      root = Path(tmp)
      wt, work, lock = root / "wt", root / "work", root / "Cargo.lock"
      deps = work / "target" / "release" / "deps"
      (wt / "src").mkdir(parents=True)
      deps.mkdir(parents=True)
      exe = deps / "integration_test-123"
      for path, txt in (
          (lock, "# pinned\n"),
          (exe, "bin"),
          (deps / "libfoo.so.1", "so"),
          (deps / "ignore.sock", "sock"),
      ):
        path.write_text(txt, encoding="utf-8")
      out = _artifact_json("integration_test", executable=str(exe))
      res = subprocess.CompletedProcess([], 0, stdout=out, stderr="")
      cli = ["--cargo-offline", "--cargo-lockfile", str(lock)]
      args = bench.build_parser().parse_args(cli)
      with mock.patch.object(bench, "_git"), mock.patch.object(
          bench, "_run", return_value=res
      ) as run_mock:
        dest, libs = bench.build_benchmark_binary(
            wt, "deadbeef", "b", work, args
        )
      got_lock = (wt / "src" / "Cargo.lock").read_text(encoding="utf-8")
      self.assertEqual(got_lock, "# pinned\n")
      self.assertEqual(run_mock.call_args.kwargs["cwd"], wt / "src")
      self.assertTrue(dest.is_file())
      self.assertTrue((libs / "libfoo.so.1").is_file())
      self.assertFalse((libs / "ignore.sock").exists())


if __name__ == "__main__":
  unittest.main()
