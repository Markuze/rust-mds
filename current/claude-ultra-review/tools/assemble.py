#!/usr/bin/env python3
"""Build ultra_review.md and ultra_fix_proposal.md from templates and fragments.

Usage: assemble.py <evidence-dir> [<repo-root>]
Reads assembly/*.tmpl.md and synthesis/render/*.md (run render.py first).
A placeholder is a line {{name}} or an inline {{name}}; name.md in
synthesis/render/ or assembly/ fills it. assembly/corrections.json then
applies audited text corrections (old, new, expected count, reason) to the
editor text, for example citation ranges that end past the end of a file. The documents become the source of
truth after assembly: running this script again removes all later edits.
"""
import json
import os
import re
import sys

DOCS = (('ultra_review.tmpl.md', 'ultra_review.md'), ('ultra_fix_proposal.tmpl.md', 'ultra_fix_proposal.md'))
PH = re.compile(r'\{\{([a-z0-9-]+)\}\}')


def fragment(d, name):
    for folder in ('synthesis/render', 'assembly'):
        p = os.path.join(d, folder, name + '.md')
        if os.path.exists(p):
            return open(p, encoding='utf-8').read().rstrip('\n')
    sys.exit('missing fragment: %s' % name)


def main():
    d = sys.argv[1]
    root = sys.argv[2] if len(sys.argv) > 2 else '.'
    for tmpl, out in DOCS:
        text = open(os.path.join(d, 'assembly', tmpl), encoding='utf-8').read()
        text = PH.sub(lambda m: fragment(d, m.group(1)), text)
        if PH.search(text):
            sys.exit('unfilled placeholder in %s' % out)
        corr = os.path.join(d, 'assembly', 'corrections.json')
        for c in (json.load(open(corr)) if os.path.exists(corr) else []):
            if c['doc'] != out:
                continue
            if text.count(c['old']) != c['count']:
                sys.exit('%s: correction %r expects %d, found %d' % (out, c['old'], c['count'], text.count(c['old'])))
            text = text.replace(c['old'], c['new'])
        open(os.path.join(root, out), 'w', encoding='utf-8').write(text.rstrip('\n') + '\n')
        print('%s: %d bytes, %d lines' % (out, len(text.encode('utf-8')), text.count('\n') + 1))


if __name__ == '__main__':
    main()
