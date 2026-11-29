"""Teeth check for UR-119: seeded mutations of compare() and crash-history stay green at HEAD.

Usage: python3 -B run_teeth_check.py HEAD_TREE SCRATCH_TREE
HEAD_TREE holds scripts/ and devcluster/ of 57c30b3. SCRATCH_TREE is a new directory
outside the repository. The script copies, mutates the copy and restores it.
"""
import os
from pathlib import Path
import shutil
import subprocess
import sys

head, scratch = Path(sys.argv[1]), Path(sys.argv[2])
here = Path(__file__).resolve().parent
if scratch.exists():
    shutil.rmtree(scratch)
scratch.mkdir(parents=True)
for name in ("scripts", "devcluster"):
    shutil.copytree(head / name, scratch / name, symlinks=True)
Path("/tmp/opencode").mkdir(exist_ok=True)

M14 = [  # g3_client.py:119-120, 130, 133, 146
    ('        require((st.st_size, st.st_nlink, st.st_mtime_ns) ==\n',
     '        require((entry["size"], entry["nlink"], entry["mtime_ns"]) ==\n'),
    ('require(sha(os.pread(fd, entry["size"] + 1, 0)) == entry["sha256"], f"file data changed: {relative}")',
     'require(entry["sha256"] == entry["sha256"], f"file data changed: {relative}")'),
    ('require(attrs == entry["xattrs"], f"file xattrs changed: {relative}")', 'pass'),
    ('require(actual == set(expected), "G3 exact namespace differs")',
     'require(actual <= set(expected), "G3 exact namespace differs")'),
]
M5 = [  # crash-history.py:144-145
    ('                    if attr != (b"acknowledged" if object_id in attrs else None):\n                        return False\n',
     '                    pass\n'),
]


def mutate(path, pairs):
    text = path.read_text()
    for old, new in pairs:
        assert text.count(old) == 1, old
        text = text.replace(old, new)
    path.write_text(text)


def run(label, modules, extra_env=None):
    env = dict(os.environ, PYTHONDONTWRITEBYTECODE="1", PYTHONPATH=str(scratch / "scripts"))
    env.update(extra_env or {})
    result = subprocess.run([sys.executable, "-B", "-W", "ignore", "-m", "unittest", *modules],
                            cwd=scratch / "scripts/tests", env=env, capture_output=True, text=True, timeout=900)
    tail = [line for line in result.stderr.splitlines() if line.startswith(("Ran ", "OK", "FAILED", "FAIL:"))]
    print(f"{label}: exit={result.returncode} " + " | ".join(tail))


suites = ["test_g3_application", "test_g3_history"]
proto = ["test_compare_loss"]
shutil.copy(here / "test_compare_loss.py", scratch / "scripts/tests/test_compare_loss.py")
prototype_env = {"SCRATCH_TREE": str(scratch)}
run("HEAD: existing suites", suites)
run("HEAD: prototype negative cases", proto, prototype_env)
client = scratch / "scripts/g3_client.py"
original = client.read_text()
mutate(client, M14)
run("M1-M4 (g3_client.py:119-120,130,133,146): existing suites", suites)
run("M1-M4: prototype negative cases", proto, prototype_env)
client.write_text(original)
history = scratch / "scripts/crash-history.py"
original = history.read_text()
mutate(history, M5)
run("M5 (crash-history.py:144-145): existing suites", suites)
history.write_text(original)
