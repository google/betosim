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
"""Unit tests for NetsimClient capture helpers."""

import types
import unittest

from netsim_grpc import netsim_client
from netsim_grpc.proto.netsim import common_pb2, frontend_pb2, model_pb2


class NetsimClientCaptureTest(unittest.TestCase):

  def setUp(self):
    super().setUp()
    cap = model_pb2.Capture
    captures = [
        cap(id=10, chip_kind=common_pb2.WIFI, device_name='px', valid=False),
        cap(id=11, chip_kind=common_pb2.WIFI, device_name='px', valid=True),
        cap(id=12, chip_kind=common_pb2.BLUETOOTH, device_name='o', valid=True),
    ]
    resp = frontend_pb2.ListCaptureResponse(captures=captures)
    self._patched = []
    self._client = object.__new__(netsim_client.NetsimClient)
    self._client._stub = types.SimpleNamespace(
        ListCapture=lambda _: resp,
        PatchCapture=lambda r: self._patched.append((r.id, r.patch.state)),
    )

  def test_set_capture_skips_detached(self):
    self._client.set_capture('px', common_pb2.WIFI, True)
    self._client.set_capture('px', common_pb2.WIFI, False)
    self.assertEqual(self._patched, [(11, True), (11, False)])

  def test_set_capture_all_skips_detached(self):
    self._client.set_capture_all(True)
    self._client.set_capture_all(False)
    self.assertEqual(
        self._patched, [(11, True), (12, True), (11, False), (12, False)]
    )

  def test_get_captures_keeps_detached(self):
    self.assertEqual([c.id for c in self._client.get_captures()], [10, 11, 12])
