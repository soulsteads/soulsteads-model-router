"""Unit coverage for the Headroom fixture readiness deadline."""

import json
import unittest
from unittest.mock import patch

import headroom_failure_validation as fixture


class ReadinessTests(unittest.TestCase):
    def setUp(self):
        self.now = 0.0
        refresh = patch.object(fixture, "REFRESH_SECONDS", 40, create=True)
        refresh.start()
        self.addCleanup(refresh.stop)
        for name, replacement in (
            ("monotonic", lambda: self.now),
            ("sleep", self.advance),
        ):
            patcher = patch.object(fixture.time, name, replacement)
            patcher.start()
            self.addCleanup(patcher.stop)

    def advance(self, seconds):
        self.now += seconds

    def health(self, path, *, timeout=12):
        self.assertEqual(path, "/healthz")
        self.assertGreater(timeout, 0)
        return 200, json.dumps({"routes": {
            "physical-26": {"state": "serving"},
            "adapter-28": {"state": "serving" if self.now >= 40 else "unhealthy"},
        }})

    def test_waits_through_configured_refresh(self):
        with patch.object(fixture, "fetch", self.health):
            routes = fixture.wait_serving()
        self.assertEqual(routes["adapter-28"]["state"], "serving")

    def test_deadline_bounds_polls_and_reports_last_observed_states(self):
        def fetch(path, *, timeout=12):
            remaining = 50 - self.now
            self.assertGreater(remaining, 0)
            self.assertLessEqual(timeout, remaining)
            if self.now > 0:
                raise OSError("health endpoint unavailable")
            return self.health(path, timeout=timeout)

        with patch.object(fixture, "fetch", fetch):
            with self.assertRaisesRegex(AssertionError, r"physical-26.*serving.*adapter-28.*unhealthy"):
                fixture.wait_serving()
        self.assertAlmostEqual(self.now, 50)
