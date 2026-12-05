"""Check how short physical USB sessions report the enumeration result."""
from contextlib import nullcontext
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from attach import bridge


class ImmediateExporter:
    def __init__(self, target):
        self.target = target

    def start(self):
        self.target()

    def is_alive(self):
        return False

    def join(self):
        pass


class ShortSessionTest(unittest.TestCase):
    def bridge_with_short_session(self, read_descriptor):
        device = SimpleNamespace(descriptor_read=False)
        guest = SimpleNamespace(monitor=lambda: nullcontext(Mock()))

        def export_then_disconnect(_listener, _guest, device, _done, _present):
            device.descriptor_read = read_descriptor

        with patch("attach.Thread", ImmediateExporter), \
                patch("attach.export_device", side_effect=export_then_disconnect), \
                patch("attach.remove_guest_device") as cleanup:
            try:
                return bridge(guest, device, lambda: True)
            finally:
                cleanup.assert_called_once()

    def test_read_before_mode_change_remains_successful(self):
        self.assertTrue(self.bridge_with_short_session(read_descriptor=True))

    def test_no_read_or_attachment_reports_timeout(self):
        with self.assertRaises(TimeoutError):
            self.bridge_with_short_session(read_descriptor=False)


if __name__ == "__main__":
    unittest.main()
