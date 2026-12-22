#!/usr/bin/env python3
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

"""Interleaved A/B and A/A runner for the opt-in Wi-Fi RX microbenchmark."""

from __future__ import annotations

import argparse
from collections.abc import Iterator, Sequence
import contextlib
import fractions
import math
import os
from pathlib import Path
import shutil
import signal
import stat
import statistics
import subprocess
import sys
import tempfile
from typing import NamedTuple

import utils

BAZEL_SHUTDOWN_TIMEOUT_S = 60
BAZEL_TEST_TARGET = "//src/wifi-actor:integration-test"
BENCH_TEST_NAME = "run_rx_packet_path_benchmarks"
# rules_rust places rust_test binaries under a hashed test-<id>/ directory, so
# query DefaultInfo instead of hardcoding a bazel-bin path.
CQUERY_EXECUTABLE_EXPR = (
    "providers(target)['DefaultInfo'].files_to_run.executable.path"
)
HIGHER_IS_BETTER_UNITS = frozenset({"kops"})
METRIC_PREFIX = "METRIC\t"
TSV_HEADER = "round\tarm\tmetric\tunit\tvalue\n"


class BazelConfig(NamedTuple):
  binary: Path
  startup_opts: tuple[str, ...]
  build_configs: tuple[str, ...]
  env: dict[str, str]
  jobs: int | None = None


class MetricRow(NamedTuple):
  round_num: int
  arm: str
  metric: str
  unit: str
  value: float


class MetricSummary(NamedTuple):
  metric: str
  unit: str
  rounds: int
  base_median: float
  base_iqr: float
  cand_median: float
  cand_iqr: float
  delta_pct: float
  cand_wins: int
  raw_p: float
  holm_p: float = 1.0
  significant: bool = False


def exact_wilcoxon_two_sided(
    baseline: Sequence[float], candidate: Sequence[float]
) -> float:
  """Returns the exact two-sided paired Wilcoxon signed-rank p-value."""
  if len(baseline) != len(candidate):
    raise ValueError("Series lengths differ")
  diffs = [d for b, c in zip(baseline, candidate) if (d := round(c - b, 6))]
  n = len(diffs)
  if not n:
    return 1.0
  abs_diffs = sorted((abs(d), i) for i, d in enumerate(diffs))
  ranks, idx = [0.0] * n, 0
  while idx < n:
    end = idx
    while end + 1 < n and abs_diffs[end + 1][0] == abs_diffs[idx][0]:
      end += 1
    avg = (idx + end + 2) / 2.0
    for pos in range(idx, end + 1):
      ranks[abs_diffs[pos][1]] = avg
    idx = end + 1
  w_pos = sum(r for r, d in zip(ranks, diffs) if d > 0)
  w_min = min(w_pos, n * (n + 1) / 2.0 - w_pos)
  target, total = int(round(w_min * 2)), n * (n + 1)
  dp = [1] + [0] * total
  for rank in ranks:
    step = int(round(rank * 2))
    for w in range(total, step - 1, -1):
      dp[w] += dp[w - step]
  return min(1.0, float(fractions.Fraction(2 * sum(dp[: target + 1]), 1 << n)))


def holm_bonferroni(p_values: Sequence[float]) -> list[float]:
  """Applies step-down Holm-Bonferroni family-wise error rate adjustment."""
  count = len(p_values)
  adjusted = [0.0] * count
  running_max = 0.0
  for rank, idx in enumerate(sorted(range(count), key=p_values.__getitem__)):
    running_max = max(running_max, min(1.0, p_values[idx] * (count - rank)))
    adjusted[idx] = running_max
  return adjusted


def median_and_iqr(values: Sequence[float]) -> tuple[float, float]:
  """Returns (median, exclusive IQR) for a non-empty numeric sequence."""
  if len(values) == 1:
    return values[0], 0.0
  qs = statistics.quantiles(values, n=4, method="exclusive")
  return statistics.median(values), qs[2] - qs[0]


def interleaved_arm_order(
    round_num: int, base_lbl: str, cand_lbl: str
) -> tuple[str, str]:
  """Returns counterbalanced AB/BA order for a 1-based round."""
  return (base_lbl, cand_lbl) if round_num % 2 else (cand_lbl, base_lbl)


def parse_metric_lines(
    stdout: str, round_num: int, arm: str
) -> list[MetricRow]:
  """Extracts METRIC rows emitted by `run_rx_packet_path_benchmarks`."""
  rows: list[MetricRow] = []
  for raw_line in stdout.splitlines():
    marker = raw_line.find(METRIC_PREFIX)
    if marker < 0:
      continue
    fields = raw_line[marker:].strip().split("\t")
    if len(fields) != 4 or fields[0] != "METRIC":
      raise ValueError(f"Malformed METRIC line: {raw_line!r}")
    val = float(fields[3])
    if not math.isfinite(val):
      raise ValueError(f"Non-finite METRIC value: {raw_line!r}")
    rows.append(MetricRow(round_num, arm, fields[1], fields[2], val))
  return rows


def parse_tsv(tsv_path: Path) -> list[MetricRow]:
  """Parses a 5-column results TSV (`round, arm, metric, unit, value`)."""
  rows: list[MetricRow] = []
  with tsv_path.open(encoding="utf-8") as handle:
    for line_num, raw_line in enumerate(handle, start=1):
      line = raw_line.strip()
      if not line or line.startswith("round\t"):
        continue
      fields = line.split("\t")
      if len(fields) != 5:
        raise ValueError(f"{tsv_path}:{line_num}: expected 5 fields")
      round_num, val = int(fields[0]), float(fields[4])
      if not math.isfinite(val):
        raise ValueError(f"{tsv_path}:{line_num}: non-finite {fields[4]!r}")
      rows.append(MetricRow(round_num, fields[1], fields[2], fields[3], val))
  return rows


def write_tsv(tsv_path: Path, rows: Sequence[MetricRow]) -> None:
  """Writes recorded metric observations to a UTF-8 TSV file."""
  tsv_path.parent.mkdir(parents=True, exist_ok=True)
  lines = [
      f"{r.round_num}\t{r.arm}\t{r.metric}\t{r.unit}\t{r.value:.2f}\n"
      for r in rows
  ]
  tsv_path.write_text(TSV_HEADER + "".join(lines), encoding="utf-8")


def resolve_arm_labels(
    rows: Sequence[MetricRow], base_lbl: str | None, cand_lbl: str | None
) -> tuple[str, str]:
  """Resolves the ordered (baseline, candidate) arm labels present in rows."""
  observed = list(dict.fromkeys(r.arm for r in rows))
  if not observed:
    raise ValueError("No benchmark observations found")
  if base_lbl or cand_lbl:
    if not (base_lbl and cand_lbl) or base_lbl == cand_lbl:
      raise ValueError("Pass two distinct baseline and candidate labels")
    missing = [l for l in (base_lbl, cand_lbl) if l not in observed]
    if missing:
      raise ValueError(f"Requested arm(s) {missing} not in {observed}")
    return base_lbl, cand_lbl
  if len(observed) != 2:
    raise ValueError(f"Expected exactly 2 arms, found {observed}")
  return observed[0], observed[1]


def summarize_rows(
    rows: Sequence[MetricRow],
    base_lbl: str | None = None,
    cand_lbl: str | None = None,
    alpha: float = 0.05,
) -> tuple[str, str, list[MetricSummary]]:
  """Computes paired medians, IQRs, wins, Wilcoxon p, and Holm-Bonferroni."""
  if not 0.0 < alpha < 1.0:
    raise ValueError(f"alpha must be in (0, 1), got {alpha}")
  base_arm, cand_arm = resolve_arm_labels(rows, base_lbl, cand_lbl)
  metric_order = list(dict.fromkeys((r.metric, r.unit) for r in rows))
  by_metric: dict[str, dict[str, dict[int, float]]] = {}
  for r in rows:
    arm_map = by_metric.setdefault(r.metric, {}).setdefault(r.arm, {})
    if r.round_num in arm_map:
      raise ValueError(f"Duplicate row: {r.round_num}/{r.arm}/{r.metric}")
    arm_map[r.round_num] = r.value

  prelim: list[MetricSummary] = []
  for metric, unit in metric_order:
    arms = by_metric[metric]
    b_map, c_map = arms.get(base_arm, {}), arms.get(cand_arm, {})
    rounds = sorted(set(b_map) & set(c_map))
    if not rounds:
      raise ValueError(f"No paired rounds for {metric!r}")
    b_vals, c_vals = [b_map[r] for r in rounds], [c_map[r] for r in rounds]
    b_stat, c_stat = median_and_iqr(b_vals), median_and_iqr(c_vals)
    delta = (
        (c_stat[0] - b_stat[0]) / b_stat[0] * 100.0 if b_stat[0] else math.nan
    )
    higher = unit in HIGHER_IS_BETTER_UNITS
    wins = sum(c > b if higher else c < b for b, c in zip(b_vals, c_vals))
    raw_p = exact_wilcoxon_two_sided(b_vals, c_vals)
    vals = (metric, unit, len(rounds), *b_stat, *c_stat, delta, wins, raw_p)
    prelim.append(MetricSummary(*vals))
  holm_vals = holm_bonferroni([s.raw_p for s in prelim])
  adjusted = [
      s._replace(holm_p=hp, significant=hp < alpha)
      for s, hp in zip(prelim, holm_vals)
  ]
  return base_arm, cand_arm, adjusted


def format_summary(
    source: str,
    base_lbl: str,
    cand_lbl: str,
    summaries: Sequence[MetricSummary],
    alpha: float = 0.05,
) -> str:
  """Formats statistical summaries into a readable report."""
  title = f"{source}: {cand_lbl} vs {base_lbl}, alpha={alpha:g}"
  lines = [f"=== Wi-Fi RX Benchmark Summary ({title}) ==="]
  for s in summaries:
    flag = "SIGNIFICANT" if s.significant else "ok"
    lines.append(
        f"{s.metric:26s} ({s.unit:10s}): "
        f"{base_lbl}={s.base_median:8.2f} (IQR {s.base_iqr:7.2f}) | "
        f"{cand_lbl}={s.cand_median:8.2f} (IQR {s.cand_iqr:7.2f}) | "
        f"delta={s.delta_pct:+6.1f}% ({s.cand_wins:2d}/{s.rounds} wins) | "
        f"p={s.raw_p:.4g}, p_holm={s.holm_p:.4g} [{flag}]"
    )
  raw_sig = sum(s.raw_p < alpha for s in summaries)
  holm_sig = sum(s.significant for s in summaries)
  lines.append(
      f"Holm-Bonferroni significant (p_holm < {alpha:g}): "
      f"{holm_sig}/{len(summaries)} (raw: {raw_sig}/{len(summaries)})"
  )
  return "\n".join(lines)


def extract_test_executable(cquery_stdout: str, exec_root: Path) -> Path:
  """Resolves the single executable path printed by `bazel cquery`."""
  lines = [line.strip() for line in cquery_stdout.splitlines() if line.strip()]
  if len(lines) != 1:
    raise RuntimeError(
        f"Expected 1 executable for {BAZEL_TEST_TARGET}, got {lines!r}"
    )
  return exec_root / lines[0]


def _aosp_lookup_root(repo_dir: Path) -> Path:
  """Returns the candidate Android tree root two levels above repo_dir."""
  # Avoid returning None so utils helpers never fall back to this script's tree.
  return repo_dir.parents[1] if len(repo_dir.parents) >= 2 else repo_dir


def _bazel_startup_options(output_base: Path) -> tuple[str, ...]:
  """Uses a dedicated output_base while keeping any shared install_base."""
  opts = [f"--output_base={output_base}"]
  for opt in utils.get_bazel_startup_options():
    if not opt.startswith("--output_base="):
      opts.append(opt)
  return tuple(opts)


def _is_junction(path: Path) -> bool:
  """Returns True for Windows NTFS directory junctions (Python 3.10+)."""
  isjunction = getattr(os.path, "isjunction", None)
  if isjunction is not None:
    return bool(isjunction(path))
  tag = getattr(stat, "IO_REPARSE_TAG_MOUNT_POINT", None)
  if tag is None:
    return False
  try:
    return getattr(os.lstat(path), "st_reparse_tag", 0) == tag
  except OSError:
    return False


def _add_owner_mode(path: Path, bits: int) -> None:
  try:
    if _is_junction(path):
      return
    st = os.lstat(path)
    if not stat.S_ISLNK(st.st_mode) and (st.st_mode & bits) != bits:
      os.chmod(path, st.st_mode | bits)
  except OSError:
    pass


def _rmtree_readonly(path: Path) -> None:
  """Removes a tree of read-only files without traversing links or junctions."""
  if path.is_symlink():
    path.unlink(missing_ok=True)
    return
  if _is_junction(path):
    with contextlib.suppress(OSError):
      path.rmdir()
    if _is_junction(path):
      print(f"Warning: failed to remove {path}", file=sys.stderr)
    return
  if not path.exists():
    return
  _add_owner_mode(path, stat.S_IRWXU)
  for dirpath, dirnames, filenames in os.walk(path, followlinks=False):
    # Bazel creates NTFS junctions for directory links on Windows; os.walk
    # followlinks=False only skips symlinks, so prune and unlink junctions here.
    kept: list[str] = []
    for name in dirnames:
      child = Path(dirpath, name)
      if _is_junction(child):
        with contextlib.suppress(OSError):
          child.rmdir()
      else:
        _add_owner_mode(child, stat.S_IRWXU)
        kept.append(name)
    dirnames[:] = kept
    if os.name == "nt":
      # POSIX unlink only checks the parent directory; skipping files avoids
      # mutating mode bits on hardlinked files.
      for name in filenames:
        _add_owner_mode(Path(dirpath, name), stat.S_IWUSR)
  shutil.rmtree(path, ignore_errors=True)
  if path.exists():
    print(f"Warning: failed to remove {path}", file=sys.stderr)


def _run(cmd: Sequence[str], **kwargs) -> subprocess.CompletedProcess[str]:
  return subprocess.run(
      cmd,
      capture_output=True,
      text=True,
      encoding="utf-8",
      errors="replace",
      **kwargs,
  )


def _git(repo: Path, *args: str, check: bool = True):
  proc = _run(["git", "-C", str(repo), *args])
  if check and proc.returncode != 0:
    raise RuntimeError(f"git {' '.join(args)} failed: {proc.stderr.strip()}")
  return proc


def _resolve_commit(repo: Path, rev: str) -> str:
  return _git(repo, "rev-parse", "--verify", f"{rev}^{{commit}}").stdout.strip()


@contextlib.contextmanager
def _detached_worktree(
    repo: Path, work_dir: Path, rev: str, *, in_tree: bool = False
) -> Iterator[Path]:
  """Creates a detached Git worktree and always removes it on exit."""
  if in_tree:
    # In-tree Bazel configs resolve the Android tree root via ../../.
    wt_dir = Path(
        tempfile.mkdtemp(prefix=".netsim_wifi_rx_bench_", dir=repo.parent)
    )
  else:
    wt_dir = work_dir / "wt"
  try:
    _git(repo, "worktree", "add", "--detach", str(wt_dir), rev)
  except BaseException:
    _rmtree_readonly(wt_dir)
    with contextlib.suppress(OSError):
      _git(repo, "worktree", "prune", check=False)
    raise
  try:
    yield wt_dir
  finally:
    proc = _git(repo, "worktree", "remove", "--force", str(wt_dir), check=False)
    if proc.returncode != 0 or wt_dir.exists():
      _rmtree_readonly(wt_dir)
      _git(repo, "worktree", "prune", check=False)


def _run_bazel(
    bazel: BazelConfig,
    wt_dir: Path,
    subcmd: str,
    *extra_args: str,
    label: str,
) -> str:
  cmd = [str(bazel.binary), *bazel.startup_opts, subcmd, *extra_args]
  proc = _run(cmd, env=bazel.env, cwd=wt_dir)
  if proc.returncode != 0:
    detail = proc.stderr.strip() or proc.stdout.strip()
    raise RuntimeError(f"bazel {subcmd} ({label}):\n{detail}")
  return proc.stdout


def _shutdown_bazel(
    bazel: BazelConfig, wt_dir: Path, output_base: Path
) -> None:
  """Stops the temporary Bazel server without masking an earlier error."""
  if not output_base.exists():
    return
  cmd = [str(bazel.binary), *bazel.startup_opts, "shutdown"]
  try:
    proc = _run(
        cmd, env=bazel.env, cwd=wt_dir, timeout=BAZEL_SHUTDOWN_TIMEOUT_S
    )
  except (OSError, subprocess.TimeoutExpired) as err:
    print(f"Warning: bazel shutdown failed: {err}", file=sys.stderr)
    return
  if proc.returncode != 0:
    detail = proc.stderr.strip() or proc.stdout.strip()
    print(f"Warning: bazel shutdown failed: {detail}", file=sys.stderr)


def build_benchmark_binary(
    wt_dir: Path,
    commit: str,
    label: str,
    work_dir: Path,
    bazel: BazelConfig,
) -> Path:
  """Builds the release wifi-actor integration test binary for one revision."""
  print(f">>> Building {label} ({commit[:12]})...", flush=True)
  _git(wt_dir, "checkout", "--force", "--detach", commit)
  build_args = [
      "--experimental_convenience_symlinks=ignore",
      *bazel.build_configs,
  ]
  if bazel.jobs is not None:
    build_args.append(f"--jobs={bazel.jobs}")
  _run_bazel(
      bazel, wt_dir, "build", *build_args, BAZEL_TEST_TARGET, label=label
  )
  cquery_out = _run_bazel(
      bazel,
      wt_dir,
      "cquery",
      "--output=starlark",
      f"--starlark:expr={CQUERY_EXECUTABLE_EXPR}",
      *bazel.build_configs,
      BAZEL_TEST_TARGET,
      label=label,
  )
  info_out = _run_bazel(
      bazel,
      wt_dir,
      "info",
      *bazel.build_configs,
      "execution_root",
      label=label,
  )
  exec_root_str = info_out.strip()
  if not exec_root_str:
    raise RuntimeError(f"bazel info execution_root ({label}) returned empty")
  src_exe = extract_test_executable(cquery_out, Path(exec_root_str))
  if not src_exe.is_file():
    raise FileNotFoundError(f"Built benchmark binary not found: {src_exe}")
  bins_dir = work_dir / "bins"
  bins_dir.mkdir(parents=True, exist_ok=True)
  dest_exe = bins_dir / f"bench_{commit[:16]}{src_exe.suffix}"
  shutil.copy2(src_exe, dest_exe)
  # Bazel outputs are read-only (0555); allow owner write for tempdir cleanup.
  dest_exe.chmod(dest_exe.stat().st_mode | stat.S_IWUSR | stat.S_IXUSR)
  return dest_exe


def run_benchmark_arm(
    binary: Path,
    round_num: int,
    arm_lbl: str,
    args: argparse.Namespace,
) -> list[MetricRow]:
  """Executes one benchmark arm and returns its parsed METRIC rows."""
  cmd = [str(binary), BENCH_TEST_NAME, "--ignored", "--nocapture"]
  cmd.append("--test-threads=1")
  if args.pin_cpus:
    cmd = ["taskset", "-c", args.pin_cpus, *cmd]
  env = {**os.environ, "BENCH_ITERS": str(args.iters)}
  proc = _run(cmd, env=env)
  if proc.returncode != 0:
    msg = f"{proc.stderr.strip()}\n{proc.stdout.strip()}"
    raise RuntimeError(f"{arm_lbl} r{round_num} exit {proc.returncode}:\n{msg}")
  rows = parse_metric_lines(proc.stdout, round_num=round_num, arm=arm_lbl)
  if not rows:
    raise RuntimeError(f"{arm_lbl} r{round_num} emitted 0 METRIC rows")
  return rows


def run_comparison(args: argparse.Namespace) -> str:
  """Builds and runs interleaved AB/BA benchmark rounds and returns report."""
  if args.iters < 1 or args.rounds < 2 or args.rounds % 2:
    raise ValueError("--iters must be >= 1; --rounds must be even >= 2")
  if args.bazel_jobs is not None and args.bazel_jobs < 1:
    raise ValueError("--bazel-jobs must be >= 1")
  if not 0.0 < args.alpha < 1.0:
    raise ValueError(f"--alpha must be in (0, 1), got {args.alpha}")
  if args.pin_cpus and shutil.which("taskset") is None:
    raise RuntimeError(f"--pin-cpus {args.pin_cpus!r} requires taskset")

  repo_dir = Path(args.repo_dir).resolve()
  base_lbl = args.baseline_label or "baseline"
  cand_lbl = args.candidate_label or "candidate"
  if base_lbl == cand_lbl:
    raise ValueError(f"Arm labels must differ (both {base_lbl!r})")
  aosp_root = _aosp_lookup_root(repo_dir)
  in_tree = len(repo_dir.parents) >= 2 and utils.is_in_tree(aosp_root)
  if args.buildbot and not in_tree:
    raise ValueError("--buildbot requires an in-tree Android checkout")
  base_rev = _resolve_commit(repo_dir, args.base_rev)
  cand_rev = _resolve_commit(repo_dir, args.cand_rev or args.base_rev)
  bazel_bin = utils.get_bazel_path(aosp_root)
  build_env = dict(os.environ)
  build_configs = tuple(
      utils.get_bazel_build_configs(args, build_env, aosp=aosp_root)
  )

  with tempfile.TemporaryDirectory(
      prefix="netsim_wifi_rx_bench_", ignore_cleanup_errors=True
  ) as tmp_str:
    work_dir = Path(tmp_str)
    output_base = work_dir / "bazel_output"
    bazel = BazelConfig(
        binary=bazel_bin,
        startup_opts=_bazel_startup_options(output_base),
        build_configs=build_configs,
        env=build_env,
        jobs=args.bazel_jobs,
    )
    arms: dict[str, Path] = {}
    try:
      with _detached_worktree(
          repo_dir, work_dir, base_rev, in_tree=in_tree
      ) as wt_dir:
        try:
          arms[base_lbl] = build_benchmark_binary(
              wt_dir, base_rev, base_lbl, work_dir, bazel
          )
          arms[cand_lbl] = (
              arms[base_lbl]
              if cand_rev == base_rev
              else build_benchmark_binary(
                  wt_dir, cand_rev, cand_lbl, work_dir, bazel
              )
          )
        finally:
          _shutdown_bazel(bazel, wt_dir, output_base)
    finally:
      _rmtree_readonly(output_base)

    all_rows: list[MetricRow] = []
    for r in range(1, args.rounds + 1):
      for arm in interleaved_arm_order(r, base_lbl, cand_lbl):
        all_rows.extend(run_benchmark_arm(arms[arm], r, arm, args))
    if args.out_tsv:
      write_tsv(Path(args.out_tsv), all_rows)
    source = str(args.out_tsv or f"{base_rev[:12]}..{cand_rev[:12]}")

  b_arm, c_arm, sums = summarize_rows(all_rows, base_lbl, cand_lbl, args.alpha)
  return format_summary(source, b_arm, c_arm, sums, args.alpha)


def build_parser() -> argparse.ArgumentParser:
  """Constructs the CLI argument parser."""
  default_repo = Path(__file__).resolve().parent.parent
  p = argparse.ArgumentParser(description="Wi-Fi RX A/B or A/A bench runner.")
  p.add_argument("--stats-only", type=Path, help="Summarize an existing TSV.")
  p.add_argument("--repo-dir", type=Path, default=default_repo, help="Repo.")
  p.add_argument("--base-rev", default="HEAD", help="Baseline Git revision.")
  p.add_argument("--cand-rev", default=None, help="Candidate revision.")
  p.add_argument("--baseline-label", default=None, help="Baseline arm label.")
  p.add_argument("--candidate-label", default=None, help="Candidate arm label.")
  p.add_argument("--rounds", type=int, default=20, help="Even AB/BA rounds.")
  p.add_argument("--iters", type=int, default=10_000, help="BENCH_ITERS.")
  p.add_argument("--pin-cpus", default="", help="Optional taskset CPU list.")
  p.add_argument("--out-tsv", type=Path, default=None, help="Output TSV path.")
  p.add_argument("--alpha", type=float, default=0.05, help="Holm alpha.")
  p.add_argument(
      "--buildbot",
      action="store_true",
      help="Use in-tree CI Bazel config (--config=ci).",
  )
  p.add_argument(
      "--hermetic",
      action="store_true",
      help="Use hermetic in-tree Bazel SDKs (--config=hermetic).",
  )
  p.add_argument(
      "--bazel-jobs",
      type=int,
      default=None,
      help="Optional Bazel --jobs limit.",
  )
  return p


def main(argv: Sequence[str] | None = None) -> int:
  """CLI entry point."""
  signal.signal(signal.SIGTERM, lambda s, _f: sys.exit(128 + s))
  args = build_parser().parse_args(argv)
  try:
    if args.stats_only is not None:
      rows = parse_tsv(args.stats_only)
      b, c, s = summarize_rows(
          rows, args.baseline_label, args.candidate_label, args.alpha
      )
      report = format_summary(str(args.stats_only), b, c, s, args.alpha)
    else:
      report = run_comparison(args)
  except (OSError, RuntimeError, ValueError) as err:
    print(f"Error: {err}", file=sys.stderr)
    return 1
  print(report)
  return 0


if __name__ == "__main__":
  sys.exit(main())
