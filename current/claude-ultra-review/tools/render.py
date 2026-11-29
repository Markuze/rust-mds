#!/usr/bin/env python3
"""Render Markdown fragments for ultra_review.md and ultra_fix_proposal.md.

Usage: render.py <evidence-dir>
Reads synthesis/clusters-final.json, synthesis/areas.json,
synthesis/synthesis-result.json, findings-slim.jsonl and the probes/ folder.
Writes synthesis/render/*.md and synthesis/render/plan.json.
The fragments are inputs of tools/assemble.py. After assembly, the two
documents are the source of truth: do not render over edited documents.
"""
import collections
import json
import os
import re
import sys

SEV = ['critical', 'high', 'medium', 'low', 'info']
PRI = ['now', 'next', 'later']
WAVE = ['W0', 'W1', 'W2']
LANE_OF_AREA = {
    'engine-durability': 'A', 'engine-caps-locks': 'A', 'engine-namespace': 'A', 'engine-retry-shards': 'A',
    'store': 'B',
    'msgr': 'C', 'auth-denc': 'C', 'monc': 'C', 'proto': 'C', 'osdc': 'C',
    'mds-daemon': 'D', 'mds-security': 'D', 'mds-session-output': 'D', 'mds-runtime-recovery': 'D',
    'tests-ci': 'E', 'deploy-devcluster': 'E', 'qa-tooling': 'E',
    'untracked': 'F',
}
LANE_TITLE = {
    'A': 'engine crate', 'B': 'store crate', 'C': 'wire and cluster clients (msgr, auth, denc, monc, proto, osdc)',
    'D': 'MDS daemon crate (rmds)', 'E': 'tests, CI, dev cluster and QA tooling', 'F': 'untracked work (owners only)',
}
EV = 'current/claude-ultra-review'
# Fixes that turn the offline CI lane green. Every later fix needs green gates.
FIRST = ('UR-094', 'UR-095')
CARGO_TEST = re.compile(r'cargo test[^;|()&>]*')


def cell(s):
    s = (s or '').replace('\n', ' ').replace('|', '\\|').strip()
    return s


def para(s):
    return (s or '').strip()


def code_loc(loc):
    return '`%s`' % loc


def sev_rank(s):
    return SEV.index(s) if s in SEV else len(SEV)


def load(d):
    clusters = json.load(open(os.path.join(d, 'synthesis/clusters-final.json')))['clusters']
    areas = json.load(open(os.path.join(d, 'synthesis/areas.json')))
    res = json.load(open(os.path.join(d, 'synthesis/synthesis-result.json')))
    findings = {}
    for line in open(os.path.join(d, 'findings-slim.jsonl')):
        f = json.loads(line)
        findings[f['id']] = f
    return clusters, areas, res, findings


def index_result(res):
    issues, fixes, summaries, regroup = {}, {}, {}, []
    for a in res.get('areas') or []:
        if not a:
            continue
        summaries[a['area']] = a.get('summary')
        for ch in a.get('chunks') or []:
            if not ch:
                continue
            for i in ch.get('issues') or []:
                issues[i['cid']] = i
            for f in ch.get('fixes') or []:
                fixes[f['cid']] = f
            regroup.extend(ch.get('regroup') or [])
    probes = {p['cid']: p for p in (res.get('probes') or []) if p}
    return issues, fixes, summaries, probes, regroup


def probe_word(p):
    if not p:
        return ''
    return {'yes': 'reproduced', 'partial': 'partly reproduced', 'no': 'not reproduced',
            'not-attempted': 'not attempted'}.get(p['reproduced'], p['reproduced'])


def probe_commands(p):
    cmds = []
    for m in CARGO_TEST.findall((p or {}).get('command') or ''):
        m = re.sub(r'\s+2$', '', m.strip())
        if m.startswith('cargo test --') and m not in cmds:
            cmds.append(m)
    return cmds


def probe_lines(d, c, p):
    """Lines that tell an agent how to get the reproduction test of fix c."""
    folder = os.path.join(d, 'probes', c)
    files = sorted(os.listdir(folder)) if os.path.isdir(folder) else []
    rel = '%s/probes/%s' % (EV, c)
    out = []
    if 'probe.patch' in files:
        cmds = probe_commands(p)
        run = ('; run: ' + '; '.join('`%s`' % x for x in cmds)) if cmds else ''
        out.append('- **Probe:** %s at HEAD. Apply: `git apply %s/probe.patch`%s. It must fail before the fix and pass after it.'
                   % (probe_word(p), rel, run))
    elif any(x.startswith('editor_probe_') for x in files):
        t = [x for x in files if x.startswith('editor_probe_')][0]
        out.append('- **Probe:** editor probe `%s/%s` (copy it to `crates/engine/tests/`; its log is `%s/editor-probe-run.log`).' % (rel, t, rel))
    elif p and p.get('reproduced') == 'not-attempted' or c in ('UR-007', 'UR-015'):
        out.append('- **Probe:** none. The model safety filter stopped the probe agent. Write the test that the Reproduction test paragraph describes.')
    else:
        out.append('- **Probe:** none. Write the test that the Reproduction test paragraph describes.')
    protos = [x for x in files if x.startswith('editor-fix-prototype')]
    if 'fix-check.patch' in files:
        protos.append('fix-check.patch')
    if protos:
        out.append('- **Fix sketch:** %s (applies to HEAD; written to check the probe, not reviewed as a fix).'
                   % ', '.join('`%s/%s`' % (rel, x) for x in protos))
    return out


def waves(fixes):
    """Wave = priority, pulled forward to the earliest wave of any dependent fix."""
    wave = {c: PRI.index(f.get('priority')) if f.get('priority') in PRI else 2 for c, f in fixes.items()}
    changed = True
    while changed:
        changed = False
        for c, f in fixes.items():
            for x in f.get('depends_on') or []:
                if x in wave and wave[x] > wave[c]:
                    wave[x] = wave[c]
                    changed = True
    return wave


def main():
    d = sys.argv[1]
    out = os.path.join(d, 'synthesis/render')
    os.makedirs(out, exist_ok=True)
    clusters, areas, res, findings = load(d)
    issues, fixes, summaries, probes, regroup = index_result(res)
    area_title = {a['key']: a['title'] for a in areas}
    area_order = [a['key'] for a in areas]
    area_num = {a: n for n, a in enumerate(area_order, 1)}
    cl = {c['cid']: c for c in clusters}
    wave = waves(fixes)
    lane = {c: LANE_OF_AREA.get(cl[c]['area'], 'F') for c in cl}

    def sev_of(cid):
        i = issues.get(cid)
        return (i or {}).get('severity') or cl[cid]['severity']

    def title_of(cid):
        i = issues.get(cid)
        return (i or {}).get('title') or cl[cid]['title']

    def loc_of(cid):
        i = issues.get(cid)
        if i and i.get('locations'):
            return i['locations'][0]
        f = findings.get(cl[cid]['primary'])
        return '%s:%s' % (f['file'], f['line']) if f else ''

    def pri(c):
        return fixes[c].get('priority') if fixes[c].get('priority') in PRI else 'later'

    ordered = sorted(cl, key=lambda c: (sev_rank(sev_of(c)), area_order.index(cl[c]['area']) if cl[c]['area'] in area_order else 99, c))

    # Counts table.
    counts = collections.defaultdict(collections.Counter)
    for c in cl:
        counts[cl[c]['area']][sev_of(c)] += 1
    lines = ['| Area (section 5.N) | Critical | High | Medium | Low | Info | Total |', '|---|---:|---:|---:|---:|---:|---:|']
    tot = collections.Counter()
    for a in area_order:
        if not counts[a]:
            continue
        row = counts[a]
        tot.update(row)
        lines.append('| 5.%d %s | %s | %s |' % (area_num[a], cell(area_title[a]), ' | '.join(str(row[s]) for s in SEV), sum(row.values())))
    lines.append('| **Total** | %s | **%d** |' % (' | '.join('**%d**' % tot[s] for s in SEV), sum(tot.values())))
    open(os.path.join(out, 'counts.md'), 'w').write('\n'.join(lines) + '\n')

    # Top issues table: all critical and high.
    lines = ['| Issue | Severity | Area | Title | Main location | Probe | Fix wave |', '|---|---|---|---|---|---|---|']
    for c in ordered:
        if sev_of(c) not in ('critical', 'high'):
            continue
        lines.append('| [%s](#%s) | %s | %s | %s | %s | %s | %s |' % (
            c, c.lower(), sev_of(c), cell(cl[c]['area']), cell(title_of(c)), code_loc(cell(loc_of(c))),
            probe_word(probes.get(c)) or 'none', WAVE[wave[c]] if c in fixes else ''))
    open(os.path.join(out, 'top.md'), 'w').write('\n'.join(lines) + '\n')

    # Area sections of the review.
    parts = []
    for a in area_order:
        cids = [c for c in ordered if cl[c]['area'] == a]
        if not cids:
            continue
        s = summaries.get(a) or {}
        parts.append('### 5.%d %s\n' % (area_num[a], area_title[a]))
        parts.append('Area key `%s`. Fixes: [`ultra_fix_proposal.md` section 5.%d](ultra_fix_proposal.md#5%d-%s).\n'
                     % (a, area_num[a], area_num[a], re.sub(r'[^a-z0-9 -]', '', area_title[a].lower()).replace(' ', '-')))
        if s.get('assessment'):
            parts.append(para(s['assessment']) + '\n')
        if s.get('strengths'):
            parts.append('**Strengths.**\n')
            parts.extend('- %s' % para(x) for x in s['strengths'])
            parts.append('')
        parts.append('**Issues.**\n')
        parts.append('| Issue | Severity | Title | Main location | Known |')
        parts.append('|---|---|---|---|---|')
        for c in cids:
            i = issues.get(c) or {}
            known = i.get('known') or cl[c]['known']
            parts.append('| [%s](#%s) | %s | %s | %s | %s |' % (c, c.lower(), sev_of(c), cell(title_of(c)), code_loc(cell(loc_of(c))), cell(known if len(known) < 90 else known[:87] + '...')))
        parts.append('')
        if s.get('test_assessment'):
            parts.append('**Tests.** ' + para(s['test_assessment']) + '\n')
    open(os.path.join(out, 'areas.md'), 'w').write('\n'.join(parts) + '\n')

    # Cross-cutting.
    cross = res.get('cross') or {}
    parts = []
    for n, dmn in enumerate(cross.get('dimensions') or [], 1):
        parts.append('### 4.%d %s (%s)\n' % (n, dmn['title'], dmn['key']))
        parts.append(para(dmn['assessment']) + '\n')
        if dmn.get('key_issues'):
            ks = [k for k in dmn['key_issues'] if k in cl]
            parts.append('**Key issues:** ' + ', '.join('[%s](#%s) (%s)' % (k, k.lower(), sev_of(k)) for k in ks) + '\n')
        if dmn.get('sound'):
            parts.append('**What holds:**\n')
            parts.extend('- %s' % para(x) for x in dmn['sound'])
            parts.append('')
    if cross.get('themes'):
        parts.append('### 4.%d Systemic themes\n' % (len(cross.get('dimensions') or []) + 1))
        parts.extend('%d. %s' % (k, para(t)) for k, t in enumerate(cross['themes'], 1))
        parts.append('')
    open(os.path.join(out, 'cross.md'), 'w').write('\n'.join(parts) + '\n')

    # Known issues re-checked.
    lines = ['| Issue | Severity | Known reference and state at HEAD |', '|---|---|---|']
    for c in ordered:
        k = (issues.get(c) or {}).get('known') or cl[c]['known']
        if k and not k.lower().startswith('new'):
            lines.append('| [%s](#%s) | %s | %s |' % (c, c.lower(), sev_of(c), cell(k)))
    open(os.path.join(out, 'known.md'), 'w').write('\n'.join(lines) + '\n')

    # Appendix A: issues in full.
    parts = []
    for c in ordered:
        i = issues.get(c) or {}
        p = probes.get(c)
        parts.append('### %s\n' % c)
        parts.append('**%s** · %s · %s (section 5.%d)\n' % (cell(title_of(c)), sev_of(c), cl[c]['area'], area_num.get(cl[c]['area'], 0)))
        meta = ['- **Category:** %s' % (i.get('category') or cl[c]['category']),
                '- **Members:** %s' % ', '.join(cl[c]['members']),
                '- **Known:** %s' % para(i.get('known') or cl[c]['known'])]
        if i.get('locations'):
            meta.append('- **Locations:** %s' % ', '.join(code_loc(x) for x in i['locations']))
        if p:
            meta.append('- **Probe:** %s. %s Evidence: `%s/probes/%s/`.' % (probe_word(p), para(p.get('summary')), EV, c))
        if i.get('severity_note'):
            meta.append('- **Severity note:** %s' % para(i['severity_note']))
        parts.extend(meta)
        parts.append('')
        if i:
            parts.append('**Defect.** ' + para(i.get('description')) + '\n')
            parts.append('**Failure scenario.** ' + para(i.get('failure_scenario')) + '\n')
            parts.append('**Evidence.** ' + para(i.get('evidence')) + '\n')
            parts.append('**Verification.** ' + para(i.get('verification')) + '\n')
            if p and p.get('claim_corrections'):
                parts.append('**Probe corrections.** ' + para(p['claim_corrections']) + '\n')
        else:
            f = findings.get(cl[c]['primary']) or {}
            parts.append('**Defect.** ' + para(f.get('description')) + '\n')
            parts.append('**Failure scenario.** ' + para(f.get('failure_scenario')) + '\n')
            parts.append('**Evidence.** ' + para(f.get('evidence')) + '\n')
        parts.append('**Fix:** see [`ultra_fix_proposal.md`](ultra_fix_proposal.md#%s).\n' % ('fix-' + c.lower()))
    open(os.path.join(out, 'appendix-a.md'), 'w').write('\n'.join(parts) + '\n')

    # Fix proposals.
    fx = [c for c in ordered if c in fixes]

    effort = collections.defaultdict(collections.Counter)
    for c in fx:
        effort[WAVE[wave[c]]][fixes[c].get('effort', '?')] += 1
    lines = ['| Wave | Fixes | S | M | L | XL |', '|---|---:|---:|---:|---:|---:|']
    for w in WAVE:
        e = effort[w]
        lines.append('| %s | %d | %d | %d | %d | %d |' % (w, sum(e.values()), e['S'], e['M'], e['L'], e['XL']))
    open(os.path.join(out, 'fix-effort.md'), 'w').write('\n'.join(lines) + '\n')

    lanes = collections.defaultdict(collections.Counter)
    for c in fx:
        lanes[lane[c]][WAVE[wave[c]]] += 1
    lines = ['| Lane | Scope | Areas (section 5.N) | W0 | W1 | W2 | Total |', '|---|---|---|---:|---:|---:|---:|']
    for ln in sorted(lanes):
        ars = [a for a in area_order if LANE_OF_AREA.get(a) == ln]
        lines.append('| %s | %s | %s | %d | %d | %d | %d |' % (
            ln, LANE_TITLE[ln], ', '.join('5.%d `%s`' % (area_num[a], a) for a in ars),
            lanes[ln]['W0'], lanes[ln]['W1'], lanes[ln]['W2'], sum(lanes[ln].values())))
    open(os.path.join(out, 'fix-lanes.md'), 'w').write('\n'.join(lines) + '\n')

    lines = ['| Fix | Lane | Wave | Depends on (lane, wave) |', '|---|---|---|---|']
    for c in sorted(fx):
        xs = [x for x in (fixes[c].get('depends_on') or []) if x in fixes and lane[x] != lane[c]]
        if xs:
            lines.append('| [%s](#fix-%s) | %s | %s | %s |' % (c, c.lower(), lane[c], WAVE[wave[c]],
                         ', '.join('[%s](#fix-%s) (%s, %s)' % (x, x.lower(), lane[x], WAVE[wave[x]]) for x in xs)))
    open(os.path.join(out, 'fix-crosslane.md'), 'w').write('\n'.join(lines) + '\n')

    lines = []
    for c in sorted(fx, key=lambda c: (wave[c], sev_rank(sev_of(c)), c)):
        od = para(fixes[c].get('owner_decision'))
        if od and od.lower() not in ('none', 'none.', 'n/a', '-'):
            lines.append('- **[%s](#fix-%s)** (%s, %s, lane %s): %s' % (c, c.lower(), sev_of(c), WAVE[wave[c]], lane[c], od))
    open(os.path.join(out, 'fix-owner.md'), 'w').write('\n'.join(lines) + '\n')

    # Patch series: wave, then topological order by depends_on, then severity.
    placed, series = set(), []
    pending = sorted(fx, key=lambda c: (c not in FIRST, wave[c], sev_rank(sev_of(c)), c))
    while pending:
        for c in list(pending):
            deps = [x for x in (fixes[c].get('depends_on') or []) if x in fixes and x != c]
            if all(x in placed for x in deps):
                series.append(c)
                placed.add(c)
                pending.remove(c)
                break
        else:
            series.append(pending.pop(0))
            placed.add(series[-1])
    lines = ['| # | Fix | Wave | Lane | Severity | Effort | Commit subject | After | Status |',
             '|---:|---|---|---|---|---|---|---|---|']
    for n, c in enumerate(series, 1):
        f = fixes[c]
        dep = ', '.join(x for x in (f.get('depends_on') or []) if x in cl)
        lines.append('| %d | [%s](#fix-%s) | %s | %s | %s | %s | `%s` | %s | open |' % (
            n, c, c.lower(), WAVE[wave[c]], lane[c], sev_of(c), f.get('effort', ''), cell(f.get('commit_subject')), dep))
    open(os.path.join(out, 'fix-tracker.md'), 'w').write('\n'.join(lines) + '\n')

    parts = []
    for a in area_order:
        cids = [c for c in fx if cl[c]['area'] == a]
        if not cids:
            continue
        s = summaries.get(a) or {}
        parts.append('### 5.%d %s\n' % (area_num[a], area_title[a]))
        parts.append('Area key `%s`, lane %s. Review: [`ultra_review.md` section 5.%d](ultra_review.md#5%d-%s).\n'
                     % (a, LANE_OF_AREA.get(a, 'F'), area_num[a], area_num[a], re.sub(r'[^a-z0-9 -]', '', area_title[a].lower()).replace(' ', '-')))
        if s.get('fix_order'):
            parts.append('**Order.** ' + para(s['fix_order']) + '\n')
        for c in sorted(cids, key=lambda c: (wave[c], sev_rank(sev_of(c)), c)):
            f = fixes[c]
            parts.append('<a id="fix-%s"></a>\n' % c.lower())
            parts.append('#### %s: %s\n' % (c, cell(f.get('title'))))
            parts.append('- **Issue:** [%s](ultra_review.md#%s), %s: %s' % (c, c.lower(), sev_of(c), cell(title_of(c))))
            parts.append('- **Wave:** %s · **Lane:** %s · **Priority:** %s · **Effort:** %s · **Commit:** `%s`' % (
                WAVE[wave[c]], lane[c], pri(c), f.get('effort', ''), cell(f.get('commit_subject'))))
            if f.get('files'):
                parts.append('- **Files:** %s' % ', '.join('`%s`' % x for x in f['files']))
            deps = [x for x in (f.get('depends_on') or []) if x in cl]
            if deps:
                parts.append('- **Depends on:** %s' % ', '.join('[%s](#fix-%s)' % (x, x.lower()) for x in deps))
            od = para(f.get('owner_decision'))
            if od and od.lower() not in ('none', 'none.', 'n/a', '-'):
                parts.append('- **Owner decision:** %s' % od)
            parts.extend(probe_lines(d, c, probes.get(c)))
            parts.append('')
            parts.append('**Change.** ' + para(f.get('approach')) + '\n')
            parts.append('**Reproduction test.** ' + para(f.get('repro_test')) + '\n')
            parts.append('**Regression tests.** ' + para(f.get('regression_tests')) + '\n')
            parts.append('**Compatibility risk.** ' + para(f.get('compat_risk')) + '\n')
            parts.append('**Alternatives.** ' + para(f.get('alternatives')) + '\n')
    open(os.path.join(out, 'fix-areas.md'), 'w').write('\n'.join(parts) + '\n')

    # Finding -> issue -> fix map.
    lines = ['| Finding | Unit | Verified severity | Issue | Fix wave |', '|---|---|---|---|---|']
    owner = {}
    for c in cl:
        for m in cl[c]['members']:
            owner[m] = c
    for fid in sorted(findings, key=lambda x: (re.sub(r'\d+', lambda m: m.group(0).zfill(4), x))):
        c = owner.get(fid, '')
        f = findings[fid]
        lines.append('| %s | %s | %s | %s | %s |' % (fid, f['unit'], f['final_severity'], ('[%s](ultra_review.md#%s)' % (c, c.lower())) if c else 'unassigned', WAVE[wave[c]] if c in fixes else ''))
    open(os.path.join(out, 'fix-map.md'), 'w').write('\n'.join(lines) + '\n')

    # Probe table for the review.
    lines = ['| Issue | Severity | Result | Probe test command | Evidence |', '|---|---|---|---|---|']
    for c in sorted(set(probes) | {x for x in os.listdir(os.path.join(d, 'probes'))}):
        if c not in cl:
            continue
        p = probes.get(c)
        cmds = probe_commands(p)
        files = os.listdir(os.path.join(d, 'probes', c)) if os.path.isdir(os.path.join(d, 'probes', c)) else []
        if p:
            res_word = probe_word(p)
        elif any(x.startswith('editor_probe_') for x in files):
            res_word = 'editor probe'
        else:
            res_word = 'failed (safety filter)'
        lines.append('| [%s](#%s) | %s | %s | %s | `%s/probes/%s/` |' % (c, c.lower(), sev_of(c), res_word,
                     '; '.join('`%s`' % x for x in cmds) or 'none', EV, c))
    open(os.path.join(out, 'probes.md'), 'w').write('\n'.join(lines) + '\n')

    missing_issue = [c for c in cl if c not in issues]
    missing_fix = [c for c in cl if c not in fixes]
    plan = {c: {'wave': WAVE[wave[c]], 'lane': lane[c], 'priority': pri(c), 'area': cl[c]['area'],
                'severity': sev_of(c), 'depends_on': fixes[c].get('depends_on') or [],
                'series': series.index(c) + 1} for c in fx}
    json.dump(plan, open(os.path.join(out, 'plan.json'), 'w'), indent=1, sort_keys=True)
    json.dump({'clusters': len(cl), 'issues': len(issues), 'fixes': len(fixes), 'probes': len(probes),
               'missing_issue': missing_issue, 'missing_fix': missing_fix, 'regroup': regroup,
               'series': series}, open(os.path.join(out, 'render-report.json'), 'w'), indent=1)
    print('clusters %d issues %d fixes %d probes %d missing_issue %d missing_fix %d regroup %d' % (
        len(cl), len(issues), len(fixes), len(probes), len(missing_issue), len(missing_fix), len(regroup)))
    print('waves', collections.Counter(WAVE[w] for w in wave.values()))


if __name__ == '__main__':
    main()
