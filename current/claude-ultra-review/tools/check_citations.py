#!/usr/bin/env python3
"""Check path:line citations in Markdown files against the source trees.

Usage: check_citations.py <repo-root> <file.md>... [--list]
A citation is a path with a known source suffix followed by :LINE,
:LINE-LINE or a comma list. The checker resolves each path in this order:
  1. a full repository path;
  2. the most recent resolved path in the same entry (heading or fix anchor)
     that ends with the cited name, so `v1.rs:52` after `crates/msgr/src/v1.rs:40`
     resolves to that file;
  3. a unique suffix match over the repository files (tracked and untracked,
     build directories and the evidence copies under current/claude-ultra-review/
     excluded);
  4. a suffix match in the external trees: the C++ tree (/home/ubuntu/ceph),
     the kernel client tree (/mnt/workspace/ceph-client) and the Cargo registry
     sources of the locked crate versions. Several matches resolve to the first
     preferred directory (src/mds/ first).
It reports lines past the end of the resolved file. Paths that resolve
nowhere are counted as unresolved. Exit status 1 when a resolved citation
is bad or a full repository-style path (crates/..., scripts/..., ...) is
missing. A citation listed in assembly/citation-exceptions.txt (one exact
citation text per line, then ' # ' and the reason) is reported as a known
exception and does not fail the check.
"""
import collections
import os
import re
import subprocess
import sys

SUFFIX = r'(?:rs|py|sh|c|h|md|yml|yaml|toml|json|txt|cc)'
PAT = re.compile(r'(?<![\w./-])((?:[\w.-]+/)*[\w.-]+\.' + SUFFIX + r'):(\d+)(?:-(\d+))?((?:,\s?\d+(?:-\d+)?)*)')
ENTRY = re.compile(r'^(#|<a id=)')
CEPH = '/home/ubuntu/ceph'
KERNEL = '/mnt/workspace/ceph-client'
REGISTRY = os.path.expanduser('~/.cargo/registry/src')
EVIDENCE = 'current/claude-ultra-review/'
REPO_TOP = ('crates/', 'scripts/', 'devcluster/', 'design/', 'testdata/', 'tools/', 'current/', '.github/')
PREFER = ('src/mds/', 'src/client/', 'src/msg/async/', 'src/msg/', 'src/mon/', 'src/osdc/', 'src/osd/', 'src/auth/',
          'src/common/', 'src/include/', 'src/messages/', 'src/global/', 'fs/ceph/', 'net/ceph/', 'include/linux/ceph/')


def git_files(root):
    if not os.path.isdir(os.path.join(root, '.git')):
        return []
    out = subprocess.run(['git', '-C', root, 'ls-files', '--cached', '--others', '--exclude-standard'],
                         capture_output=True, text=True, check=True).stdout.split('\n')
    return [p for p in out if p]


def registry_files(repo):
    lock = os.path.join(repo, 'Cargo.lock')
    if not os.path.isdir(REGISTRY) or not os.path.exists(lock):
        return []
    pkgs = re.findall(r'name = "([^"]+)"\nversion = "([^"]+)"', open(lock).read())
    files = []
    for index in os.listdir(REGISTRY):
        for name, ver in pkgs:
            base = os.path.join(REGISTRY, index, '%s-%s' % (name, ver))
            for dp, _, fs in os.walk(base):
                for f in fs:
                    files.append(os.path.join(dp, f))
    return files


class Tree:
    def __init__(self, label, root, files):
        self.label, self.root = label, root
        self.files = files
        self.fileset = set(files)
        self.by_base = collections.defaultdict(list)
        for p in files:
            self.by_base[os.path.basename(p)].append(p)

    def suffix(self, rel):
        return [p for p in self.by_base.get(os.path.basename(rel), []) if p == rel or p.endswith('/' + rel)]

    def path(self, p):
        return p if os.path.isabs(p) else os.path.join(self.root, p)


def count_lines(path, cache):
    if path not in cache:
        with open(path, 'rb') as fh:
            data = fh.read()
        cache[path] = data.count(b'\n') + (0 if data.endswith(b'\n') else 1)
    return cache[path]


def prefer(cands):
    for pre in PREFER:
        hit = [c for c in cands if pre in c]
        if len(hit) == 1:
            return hit[0]
    return None


def main():
    args = [a for a in sys.argv[1:] if not a.startswith('--')]
    listing = '--list' in sys.argv
    repo = os.path.abspath(args[0])
    rfiles = [p for p in git_files(repo)]
    repo_tree = Tree('repo', repo, rfiles)
    plain = Tree('repo', repo, [p for p in rfiles if not p.startswith(EVIDENCE)])
    ext = [Tree('c++', CEPH, git_files(CEPH)), Tree('kernel', KERNEL, git_files(KERNEL)),
           Tree('registry', '/', registry_files(repo))]
    cache = {}
    stats = collections.Counter()
    bad, unresolved = [], collections.Counter()
    for md in args[1:]:
        recent = []
        for line in open(md, encoding='utf-8'):
            if ENTRY.match(line):
                recent = []
            for m in PAT.finditer(line):
                rel, a, b, rest = m.group(1), int(m.group(2)), m.group(3), m.group(4)
                target = None
                if rel.startswith('/'):
                    for t in [repo_tree] + ext:
                        r = t.root.rstrip('/') + '/'
                        if t.label != 'registry' and rel.startswith(r) and rel[len(r):] in t.fileset:
                            target = (t, rel[len(r):])
                    if target is None and os.path.exists(rel):
                        target = (ext[2], rel)
                elif '/' in rel and rel in repo_tree.fileset:
                    target = (repo_tree, rel)
                nums = [a] + ([int(b)] if b else []) + [int(x) for x in re.findall(r'\d+', rest or '')]

                def fits(t, p):
                    return max(nums) <= count_lines(t.path(p), cache)
                if target is None:
                    ctx = []
                    for t, p in reversed(recent):
                        if (p == rel or p.endswith('/' + rel)) and (t, p) not in ctx:
                            ctx.append((t, p))
                    if ctx:
                        target = next(((t, p) for t, p in ctx if fits(t, p)), None)
                        if target is None:
                            # No same-entry file fits: try the repository candidates, then report the context file.
                            ok = [p for p in plain.suffix(rel) if fits(plain, p)]
                            target = (plain, ok[0]) if len(ok) == 1 else ctx[0]
                if target is None and not rel.startswith('/'):
                    tree = repo_tree if rel.startswith(EVIDENCE) else plain
                    cands = tree.suffix(rel)
                    if len(cands) == 1:
                        target = (tree, cands[0])
                    elif not cands and rel.startswith(REPO_TOP):
                        bad.append((md, m.group(0), 'missing repository path'))
                        stats['repo-missing'] += 1
                        continue
                    elif len(cands) > 1:
                        ok = [p for p in cands if fits(tree, p)]
                        if len(ok) == 1:
                            target = (tree, ok[0])
                        elif not ok:
                            bad.append((md, m.group(0), 'line beyond the end of all %d candidates: %s' % (len(cands), ', '.join(cands[:4]))))
                            stats['bad-ambiguous'] += 1
                            continue
                        else:
                            unresolved['ambiguous in repository: ' + rel] += 1
                            stats['ambiguous'] += 1
                            continue
                if target is None and not rel.startswith('/'):
                    cands = [(t, p) for t in ext for p in t.suffix(rel)]
                    if len(cands) == 1:
                        target = cands[0]
                    elif len(cands) > 1:
                        pick = prefer([p for _, p in cands])
                        target = next(((t, p) for t, p in cands if p == pick), None)
                        if target is None:
                            unresolved['ambiguous external: ' + rel] += 1
                            stats['ambiguous'] += 1
                            continue
                if target is None:
                    unresolved['not found: ' + rel] += 1
                    stats['unresolved'] += 1
                    continue
                tree, p = target
                recent.append(target)
                stats[tree.label] += 1
                n = count_lines(tree.path(p), cache)
                for x in nums:
                    if x < 1 or x > n:
                        bad.append((md, m.group(0), 'line %d beyond %d lines of %s:%s' % (x, n, tree.label, p)))
                        stats['bad-' + tree.label] += 1
                        break
    exc_file = os.path.join(repo, EVIDENCE, 'assembly', 'citation-exceptions.txt')
    known = {}
    if os.path.exists(exc_file):
        for ln in open(exc_file, encoding='utf-8'):
            if ln.strip() and not ln.startswith('#'):
                cite, _, why = ln.rstrip('\n').partition(' # ')
                known[cite.strip()] = why.strip()
    exceptions = [b for b in bad if b[1] in known]
    bad = [b for b in bad if b[1] not in known]
    for md, cite, why in exceptions:
        print('%s: %s: known exception: %s' % (os.path.basename(md), cite, known[cite]))
    for md, cite, why in bad:
        print('%s: %s: %s' % (os.path.basename(md), cite, why))
    stats['bad-repo'] -= sum(1 for b in exceptions if 'repo:' in b[2])
    if listing:
        for k, v in unresolved.most_common():
            print('unresolved %4d %s' % (v, k))
    print('known exceptions: %d' % len(exceptions))
    print('resolved: repo %d, c++ %d, kernel %d, registry %d; bad: repo %d (+%d missing paths), c++ %d, kernel %d, registry %d; '
          'ambiguous %d (+%d that fit no candidate), unresolved %d' % (
              stats['repo'], stats['c++'], stats['kernel'], stats['registry'], stats['bad-repo'], stats['repo-missing'],
              stats['bad-c++'], stats['bad-kernel'], stats['bad-registry'], stats['ambiguous'], stats['bad-ambiguous'],
              stats['unresolved']))
    sys.exit(1 if bad else 0)


if __name__ == '__main__':
    main()
