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

"""Run Netsim Cargo test binaries under LeakSanitizer (liblsan.so.0)."""

from __future__ import annotations

import argparse
from collections.abc import Sequence
import os
from pathlib import Path
import platform
import re
import subprocess
import sys

_HOST_ARCH = platform.machine()
DEFAULT_CRATES = ("rootcanal", "ap", "ap-actor", "daemon")
DEFAULT_LSAN_LIB = f"/usr/lib/{_HOST_ARCH}-linux-gnu/liblsan.so.0"
DEFAULT_LSAN_OPTIONS = "print_suppressions=0"
RUNNER_ENV_VAR = f"CARGO_TARGET_{_HOST_ARCH.upper()}_UNKNOWN_LINUX_GNU_RUNNER"


def build_lsan_runner_env(
    base_env: dict[str, str],
    lsan_lib: str,
    lsan_options: str | None = None,
) -> dict[str, str]:
  """Configures Cargo's test runner to execute test binaries under LSan."""
  env = dict(base_env)
  existing = [
      p for p in re.split(r"[\s:]+", env.get("LD_PRELOAD", "").strip()) if p
  ]
  preload = ":".join(
      existing if lsan_lib in existing else [lsan_lib, *existing]
  )
  opts = (
      lsan_options
      if lsan_options is not None
      else (env.get("LSAN_OPTIONS") or DEFAULT_LSAN_OPTIONS)
  )
  env["LSAN_OPTIONS"] = opts
  env[RUNNER_ENV_VAR] = f"env LD_PRELOAD={preload}"
  return env


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
  parser = argparse.ArgumentParser(
      description="Run Netsim Cargo tests under LeakSanitizer (liblsan)."
  )
  parser.add_argument(
      "--manifest-path", type=Path, default=Path("src/Cargo.toml")
  )
  parser.add_argument("--crates", nargs="+", default=list(DEFAULT_CRATES))
  parser.add_argument("--lsan-lib", default=DEFAULT_LSAN_LIB)
  parser.add_argument("--lsan-options", default=None)
  parser.add_argument("--online", action="store_true")
  parser.add_argument(
      "cargo_args",
      nargs=argparse.REMAINDER,
      help="Extra arguments forwarded to `cargo test` (prefix with `--`)",
  )
  return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
  args = parse_args(argv)
  lsan_lib = Path(args.lsan_lib).resolve()
  if not lsan_lib.is_file():
    print(f"LSan library not found: {lsan_lib}", file=sys.stderr)
    return 2

  manifest_path = args.manifest_path.resolve()
  extra = list(args.cargo_args)
  if extra and extra[0] == "--":
    extra = extra[1:]

  cmd = ["cargo", "test", "--manifest-path", str(manifest_path)]
  if not args.online:
    cmd.append("--offline")
  for crate in args.crates:
    cmd.extend(["-p", crate])
  cmd.extend(extra)

  env = build_lsan_runner_env(os.environ, str(lsan_lib), args.lsan_options)
  return subprocess.run(
      cmd, cwd=manifest_path.parent, env=env, check=False
  ).returncode


if __name__ == "__main__":
  sys.exit(main())
