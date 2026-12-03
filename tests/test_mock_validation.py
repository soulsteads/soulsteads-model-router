"""Unit coverage for the mock HTTP fixture readiness deadline."""

import json
import unittest
from unittest.mock import patch

import mock_validation as fixture


class ReadinessTests(unittest.TestCase):
    def setUp(self):
        self.now = 0.0
        for patcher in (
            patch.object(fixture, "REFRESH_SECONDS", 30, create=True),
            patch.object(fixture.time, "monotonic", lambda: self.now),
            patch.object(fixture.time, "sleep", self.advance),
        ):
            patcher.start()
            self.addCleanup(patcher.stop)

    def advance(self, seconds):
        self.now += seconds

    def test_waits_through_refresh(self):
        def request(path, *, timeout=15):
            self.assertEqual(path, "/healthz")
            state = "serving" if self.now >= 30 else "unhealthy"
            return 200, json.dumps({"routes": {"mock": {"state": state}}})

        with patch.object(fixture, "request", request):
            fixture.wait_serving()
        self.assertGreaterEqual(self.now, 30)

    def test_deadline_bounds_health_requests_and_sleep(self):
        def request(path, *, timeout=15):
            self.assertGreater(timeout, 0)
            self.assertLessEqual(timeout, 40 - self.now)
            return 503, "{}"

        with patch.object(fixture, "request", request):
            with self.assertRaisesRegex(AssertionError, "mock routes never became serving"):
                fixture.wait_serving()
        self.assertAlmostEqual(self.now, 40)
