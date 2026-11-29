#!/usr/bin/env python3
"""Write repository-relative copies of the probe and fix-check diffs.

Usage: normalize_probes.py <evidence-dir>
The probe agents wrote `diff -ruN` output between two absolute trees:
the clean HEAD export (target-claude-ultra-review/head/) and a probe copy
(target-claude-ultra-review/probes/<UR-id>/). This script writes a copy with
a/ and b/ prefixes next to each such diff (probe.diff -> probe.patch,
fix-check.diff -> fix-check.patch), so that `git apply <file>` works from
the repository root. Diffs that already use a/ and b/ are left alone.
"""
import os
import re
import sys

HEAD = '/mnt/workspace/rust-mds/target-claude-ultra-review/head/'
PROBE = re.compile(r'/mnt/workspace/rust-mds/target-claude-ultra-review/probes/UR-\d+/')


def convert(text):
    out = []
    for line in text.splitlines(keepends=True):
        if line.startswith(('diff ', '--- ', '+++ ')):
            line = line.replace(HEAD, 'a/')
            line = PROBE.sub('b/', line)
        out.append(line)
    return ''.join(out)


def main():
    root = os.path.join(sys.argv[1], 'probes')
    for cid in sorted(os.listdir(root)):
        for src, dst in (('probe.diff', 'probe.patch'), ('fix-check.diff', 'fix-check.patch')):
            p = os.path.join(root, cid, src)
            if not os.path.exists(p):
                continue
            text = open(p, encoding='utf-8').read()
            new = convert(text)
            if '/mnt/workspace/' in ''.join(l for l in new.splitlines(keepends=True)
                                            if l.startswith(('--- ', '+++ '))):
                print('%s/%s: unconverted absolute path' % (cid, src))
                continue
            open(os.path.join(root, cid, dst), 'w', encoding='utf-8').write(new)
            print('%s/%s -> %s' % (cid, src, dst))


if __name__ == '__main__':
    main()
