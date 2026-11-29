#!/usr/bin/env python3
"""Print everything about one issue: review entry, fix entry, tracker row, probe files.

Usage: show.py UR-NNN [--row|--review|--fix|--probe]   (run from the repository root)
Reads ultra_review.md and ultra_fix_proposal.md, so it shows the current text,
including later edits. With no option it prints all parts.
"""
import os
import re
import sys

EV = 'current/claude-ultra-review'


def block(lines, start, stop):
    out, on = [], False
    for ln in lines:
        if not on and start(ln):
            on = True
        elif on and stop(ln):
            break
        if on:
            out.append(ln)
    return out


def main():
    if len(sys.argv) < 2 or not re.fullmatch(r'UR-\d{3}', sys.argv[1].upper()):
        sys.exit(__doc__)
    cid = sys.argv[1].upper()
    parts = {'review', 'fix', 'row', 'probe'}
    want = set(a.lstrip('-') for a in sys.argv[2:]) or parts
    if not want <= parts:
        sys.exit('unknown option: %s\n%s' % (', '.join(sorted(want - parts)), __doc__))
    review = open('ultra_review.md', encoding='utf-8').read().splitlines()
    fix = open('ultra_fix_proposal.md', encoding='utf-8').read().splitlines()
    anchor = '<a id="fix-%s"></a>' % cid.lower()
    if 'row' in want:
        rows = [ln for ln in fix if ln.startswith('| ') and '[%s](#fix-%s)' % (cid, cid.lower()) in ln.split('|')[2]]
        print('== Tracker row (ultra_fix_proposal.md section 4)')
        print('\n'.join(rows) or 'not found')
        print()
    if 'review' in want:
        print('== Review entry (ultra_review.md Appendix A)')
        print('\n'.join(block(review, lambda l: l == '### ' + cid,
                              lambda l: l.startswith('### ') or l.startswith('## '))) or 'not found')
        print()
    if 'fix' in want:
        print('== Fix entry (ultra_fix_proposal.md section 5)')
        print('\n'.join(block(fix, lambda l: l == anchor,
                              lambda l: l.startswith('<a id="fix-') or l.startswith('### ') or l.startswith('## '))) or 'not found')
        print()
    if 'probe' in want:
        folder = os.path.join(EV, 'probes', cid)
        print('== Probe folder')
        if os.path.isdir(folder) and os.listdir(folder):
            for name in sorted(os.listdir(folder)):
                print(os.path.join(folder, name))
        else:
            print('none')


if __name__ == '__main__':
    main()
