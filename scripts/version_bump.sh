#!/usr/bin/env bash
#
# Copyright 2022 The Android Open Source Project
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#      http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
#
# Bump the version.
#
# The CARGO_PKG_VERSION is not available for Android.bp builds
# so bump versions using a script.
#

set -euo pipefail

NO_UPLOAD=false
if [[ "${1:-}" == "--no-upload" ]]; then
  NO_UPLOAD=true
fi

# Absolute path to this script
SCRIPT=$(dirname "$(readlink -f "$0")")
export VERSION_FILE="$SCRIPT/../src/daemon/src/version.rs"
export MODULE_FILE="$SCRIPT/../MODULE.bazel"

NEW_VERSION=$(python3 - <<'EOF'
import os
import re
import sys

version_file = os.environ["VERSION_FILE"]
module_file = os.environ["MODULE_FILE"]

with open(version_file, "r", encoding="utf-8") as f:
    version_content = f.read()
m = re.search(r'^(const VERSION:\s*&str\s*=\s*")(\d+\.\d+\.)(\d+)(";)$', version_content, re.MULTILINE)
if not m:
    print(f"Error: Failed to find VERSION in {version_file}", file=sys.stderr)
    sys.exit(1)
new_version = f"{m.group(2)}{int(m.group(3)) + 1}"
updated_version = (
    version_content[:m.start()]
    + f"{m.group(1)}{new_version}{m.group(4)}"
    + version_content[m.end():]
)

with open(module_file, "r", encoding="utf-8") as f:
    module_content = f.read()
updated_module, count = re.subn(
    r'(\bmodule\s*\([^)]*\bversion\s*=\s*")[^"]+(")',
    lambda match: f"{match.group(1)}{new_version}{match.group(2)}",
    module_content,
    count=1,
    flags=re.DOTALL,
)
if count != 1:
    print(f"Error: Failed to find module version in {module_file}", file=sys.stderr)
    sys.exit(1)

with open(version_file, "w", encoding="utf-8") as f:
    f.write(updated_version)
with open(module_file, "w", encoding="utf-8") as f:
    f.write(updated_module)

print(new_version)
EOF
)

if [[ -z "$NEW_VERSION" ]]; then
  echo "Error: Failed to bump version" >&2
  exit 1
fi

echo "Bumping Netsim version to $NEW_VERSION"

# Create a CL
cd "$SCRIPT/.."
repo start "version_bump_${NEW_VERSION}" .
git commit -m "Version Bump to $NEW_VERSION" "$VERSION_FILE" "$MODULE_FILE"

if [ "$NO_UPLOAD" = true ]; then
  echo "Created commit for version $NEW_VERSION. Skipped repo upload."
  exit 0
fi

repo upload -y --cbr -o nokeycheck --label Presubmit-Ready+1 --re=formosa@google.com,shuohsu@google.com --cc=schilit@google.com .
