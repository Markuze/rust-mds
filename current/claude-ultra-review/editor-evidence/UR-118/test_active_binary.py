"""Prototype repro for UR-118: preflight must refuse an active MDS whose executable differs from --binary.

Run with HEAD_SCRIPTS=<scripts dir of 57c30b3>. Only injected boundaries; no signal or process start.
Expected at HEAD: FAIL with 'Prerequisite not raised'. Expected after the fix: OK.
"""
import hashlib
import os
from pathlib import Path
import sys
import unittest

HEAD = os.environ.get("HEAD_SCRIPTS", "/mnt/workspace/rust-mds/target-claude-ultra-review/head/scripts")
sys.path[:0] = [HEAD, HEAD + "/tests"]
Path("/tmp/opencode").mkdir(exist_ok=True)
import g3_trial as gate
import recovery_trial as base
import test_g3_application as app


class ActiveBinary(app.ControllerTests):
    def test_preflight_refuses_an_active_mds_that_runs_another_binary(self):
        self.trial.binary.write_bytes(b"reviewed")
        reviewed = hashlib.sha256(b"reviewed").hexdigest()

        def base_preflight(trial):
            trial.binary_hash = reviewed
            trial.preflight_complete = True

        self.patch(base.Trial, "preflight", autospec=True, side_effect=base_preflight)
        self.patch(gate.shutil, "which", return_value="/mocked-required-tool")
        capacity = self.patch(self.trial, "capacity_check", return_value={})
        real_read = Path.read_bytes

        def read(path):
            return b"other target-g3 build" if str(path) == "/proc/9000/exe" else real_read(path)

        self.patch(gate.Path, "read_bytes", new=read)
        send = self.patch(gate.signal, "pidfd_send_signal")
        with self.assertRaisesRegex(base.Prerequisite, "differs from --binary") as caught:
            self.trial.preflight()
        self.assertEqual(base.failure_code(caught.exception, self.trial), 2)
        capacity.assert_not_called()
        send.assert_not_called()
        self.assertFalse(self.trial.out.exists())


def load_tests(loader, tests, pattern):
    return loader.loadTestsFromName("ActiveBinary.test_preflight_refuses_an_active_mds_that_runs_another_binary",
                                    sys.modules[__name__])


if __name__ == "__main__":
    unittest.main()
