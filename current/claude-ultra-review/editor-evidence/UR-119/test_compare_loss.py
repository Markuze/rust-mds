"""Prototype of the UR-119 negative cases: compare() loss paths in process and through the cold CLI.

Run with SCRATCH_TREE=<copy of HEAD with scripts/ and devcluster/>. Local files only.
"""
import os
import sys
import unittest

S = os.environ["SCRATCH_TREE"]
sys.path[:0] = [S + "/scripts", S + "/scripts/tests"]
import g3_client as client
import test_g3_application as app


def overwrite_first_byte(root):
    st = os.stat(root / "target")
    fd = os.open(root / "target", os.O_WRONLY)
    try:
        os.pwrite(fd, b"\x01", 0)
    finally:
        os.close(fd)
    os.utime(root / "target", ns=(st.st_atime_ns, st.st_mtime_ns))


def bump_mtime(root):
    st = os.stat(root / "sized")
    os.utime(root / "sized", ns=(st.st_atime_ns, st.st_mtime_ns + 1))


MUTATIONS = {
    "data": ("file data changed: hard", overwrite_first_byte),
    "xattr-removed": ("file xattrs changed: hard", lambda r: os.removexattr(r / "target", "user.g3")),
    "xattr-added": ("file xattrs changed: hard", lambda r: os.setxattr(r / "target", "user.extra", b"x")),
    "mtime": ("file attributes changed: sized", bump_mtime),
    "size": ("file attributes changed: dirty", lambda r: os.truncate(r / "dirty", os.stat(r / "dirty").st_size - 1)),
    "nlink": ("file attributes changed: hard", lambda r: os.link(r / "target", r / "zz-third")),
    "missing": ("G3 exact namespace differs", lambda r: os.unlink(r / "progress-001")),
    "extra": ("G3 unexpected entry: zz-extra", lambda r: (r / "zz-extra").write_bytes(b"x")),
}


class CompareLoss(app.ExternalEvidenceTests):
    def test_compare_loss_paths(self):
        for name, (pattern, mutate) in MUTATIONS.items():
            with self.subTest(mutation=name):
                mount, rows = self.produce_history("native", 1)
                history = self.root / f"worker-{self.produced}" / "kernel.jsonl"
                mutate(mount / rows[0]["root"])
                with self.assertRaisesRegex(ValueError, pattern):
                    client.compare(mount, client.load_snapshot(history))
                result = self.cold_oracle(history, mount=mount)
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertRegex(result.stderr, pattern)
                self.assertNotIn('"verified": true', result.stdout)


def load_tests(loader, tests, pattern):
    return loader.loadTestsFromName("CompareLoss.test_compare_loss_paths", sys.modules[__name__])


if __name__ == "__main__":
    unittest.main()
