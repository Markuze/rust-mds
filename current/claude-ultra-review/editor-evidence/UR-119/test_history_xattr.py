"""Prototype of the UR-119 crash-history xattr cases. Run with SCRATCH_TREE=<copy of HEAD>."""
import os
import sys
import unittest

S = os.environ["SCRATCH_TREE"]
sys.path[:0] = [S + "/scripts/tests"]
import test_g3_history as hist


class HistoryXattr(hist.HistoryTests):
    def test_lost_acknowledged_xattr(self):
        os.removexattr(self.root / "alias", "user.crash-history")
        with self.assertRaisesRegex(AssertionError, "violates acknowledged"):
            hist.HISTORY.verify(self.mount, self.log)

    def test_changed_acknowledged_xattr(self):
        os.setxattr(self.root / "alias", "user.crash-history", b"changed")
        with self.assertRaisesRegex(AssertionError, "violates acknowledged"):
            hist.HISTORY.verify(self.mount, self.log)


def load_tests(loader, tests, pattern):
    suite = unittest.TestSuite()
    for name in ("test_lost_acknowledged_xattr", "test_changed_acknowledged_xattr"):
        suite.addTest(HistoryXattr(name))
    return suite


if __name__ == "__main__":
    unittest.main()
