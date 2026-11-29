#!/usr/bin/env python3
"""Split the ultra-review workflow result into evidence files.

Usage: extract.py <workflow-result.json> <out-dir>
Writes raw/<unit>.json, findings.jsonl, proposals.jsonl, compact.txt, stats.json.
"""
import json, sys, os, collections

SEV = ['critical', 'high', 'medium', 'low', 'info']

def status(v):
    if not v:
        return 'missing'
    if v.get('unverified'):
        return 'unverified'
    return 'survives' if v.get('survives') else 'refuted'

def notes(v):
    out = []
    for k in ('trace', 'refute', 'judge', 'batch'):
        n = v.get(k) if v else None
        if n:
            out.append({'lens': k, 'verdict': n.get('verdict'), 'severity': n.get('severity'),
                        'location': n.get('location'), 'correction': n.get('correction', ''),
                        'reasoning': n.get('reasoning', ''), 'reachability': n.get('reachability', '')})
    return out

def main():
    src, out = sys.argv[1], sys.argv[2]
    data = json.load(open(src))
    os.makedirs(os.path.join(out, 'raw'), exist_ok=True)
    units = []
    for rnd in ('round1', 'round2'):
        for x in data.get(rnd) or []:
            if x:
                x['round'] = rnd
                units.append(x)
    findings, proposals = [], []
    stats = collections.Counter()
    for x in units:
        u = x.get('unit') or {}
        uid = u.get('id', '?')
        json.dump(x, open(os.path.join(out, 'raw', uid + '.json'), 'w'), indent=1)
        r = x.get('review') or {}
        vmap = {v['id']: v for v in (x.get('verifications') or []) if v and 'id' in v}
        for f in r.get('findings') or []:
            v = vmap.get(f.get('id'))
            rec = dict(f)
            rec.update({'unit': uid, 'unit_title': u.get('title', ''), 'round': x['round'],
                        'status': status(v), 'final_severity': (v or {}).get('final_severity', f.get('severity')),
                        'verification_mode': (v or {}).get('mode'), 'verifier_notes': notes(v)})
            findings.append(rec)
            stats[(rec['status'], rec['final_severity'])] += 1
        for p in ((x.get('fixes') or {}).get('proposals') or []):
            q = dict(p)
            q['unit'] = uid
            proposals.append(q)
    with open(os.path.join(out, 'findings.jsonl'), 'w') as fh:
        for f in findings:
            fh.write(json.dumps(f) + '\n')
    with open(os.path.join(out, 'proposals.jsonl'), 'w') as fh:
        for p in proposals:
            fh.write(json.dumps(p) + '\n')
    order = {s: i for i, s in enumerate(SEV)}
    with open(os.path.join(out, 'compact.txt'), 'w') as fh:
        for f in sorted(findings, key=lambda f: (f['status'] != 'survives', order.get(f['final_severity'], 9), f['file'], f.get('line', 0))):
            fh.write('%s | %s | %s | %s:%s | %s | %s\n' % (f['id'], f['final_severity'], f['status'], f['file'], f.get('line'), f.get('category'), f.get('title')))
    if data.get('critic'):
        json.dump(data['critic'], open(os.path.join(out, 'critic.json'), 'w'), indent=1)
    summary = {'units': len(units), 'findings': len(findings), 'proposals': len(proposals),
               'by_status_severity': {'%s/%s' % k: n for k, n in sorted(stats.items())},
               'totals': data.get('totals')}
    json.dump(summary, open(os.path.join(out, 'stats.json'), 'w'), indent=1)
    print(json.dumps(summary, indent=1))

if __name__ == '__main__':
    main()
