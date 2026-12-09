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

"""Checks live _CRATES pins against the android-crates-io checkout.

Tagged manual in BUILD so drift never blocks CI (b/593587695).
"""

import unittest

if __package__:
  from . import crates_sync
else:
  import crates_sync


class CratesSyncTest(unittest.TestCase):

  def test_live_crates_in_sync(self):
    lrc_path, android_crates_io_dir = crates_sync.default_paths()
    self.assertTrue(
        android_crates_io_dir.is_dir(),
        "android-crates-io crates directory not found at"
        f" {android_crates_io_dir}; set ANDROID_CRATES_IO_DIR or run inside"
        " an AOSP checkout.",
    )
    errors = crates_sync.check_crates_sync(lrc_path, android_crates_io_dir)
    self.assertEqual(errors, [], "\n".join(errors))


if __name__ == "__main__":
  unittest.main()
