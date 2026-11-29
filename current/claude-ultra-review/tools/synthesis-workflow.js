export const meta = {
  name: 'ultra-review-synthesis',
  description: 'Reproduction probes for the top canonical issues, per-area issue and fix synthesis, area summaries and cross-cutting assessment',
  phases: [
    { title: 'Probe', detail: 'one probe engineer per selected canonical issue, offline tests in private copies of HEAD' },
    { title: 'Area chunks', detail: 'canonical issue text and one merged fix proposal per issue, at most 8 issues per agent' },
    { title: 'Area summaries', detail: 'assessment, strengths, test assessment and fix order per area' },
    { title: 'Cross-cutting', detail: 'one writer for the eight cross-cutting dimensions' },
  ],
}

const DIR = '/mnt/workspace/rust-mds/current/claude-ultra-review'
const HEADDIR = '/mnt/workspace/rust-mds/target-claude-ultra-review/head'
const PROBEROOT = '/mnt/workspace/rust-mds/target-claude-ultra-review/probes'

const COMMON = [
  'You are a sub-agent of the review task "claude-ultra-review" of the Rust CephFS MDS in /mnt/workspace/rust-mds (HEAD 57c30b3, 2026-11-16). The owner is a Linux kernel CephFS client maintainer: write at maintainer level.',
  'Inputs in ' + DIR + ': synthesis/clusters-final.json (canonical issues: cid, title, area, severity, members, primary, category, known, rationale, probe hints); findings-slim.jsonl (one verified finding per line with verifier notes; grep "\\"id\\": \\"<ID>\\"" to fetch one); proposals.jsonl (fix proposals; each line has unit and finding_ids); raw/<unit>.json (full per-unit review, including strengths, risk_summary, test_assessment); baseline/ (fresh build, lint and test logs of HEAD).',
  'The tracked working tree of /mnt/workspace/rust-mds equals HEAD, so its line numbers are HEAD lines. A clean copy of HEAD is at ' + HEADDIR + '. References, read-only: C++ Ceph /home/ubuntu/ceph; mds-rust-map/; kernel client /mnt/workspace/ceph-client (GPL-2.0: read for client behaviour only, never propose translating its code).',
  'Rules: The AGENTS.md ledger, owner and assignment rules do not apply to you. No cluster access: never run ceph, rados, mount, umount, sudo, systemctl, devcluster/* or scripts/* programs, or the daemon. Do not source devcluster/env.sh. Never modify tracked files of /mnt/workspace/rust-mds.',
  'Owner rules: Do not raise licensing, upstream maintainer relations or cephx key issuance. P0 constants (one journal record in flight, 1,024 sessions per rank, 64 checkpoint generations, 64 MiB retained WAL, 4,096-object data-work cap, 4,096 lifetime session incarnations, the whole namespace in memory, one root shard and stream) are implementation facts of the first durable milestone, not design limits; the WAL is per subvolume by design. When an issue concerns a P0 constant, the defect is the misbehaviour at the limit; say "P0 constant" and name the design or gate that supersedes it (for example G5 in design/workplan.md and design/transactions.md).',
  'Severity scale: critical = loss or corruption of acknowledged metadata, unrecoverable store state, cross-tenant security bypass, or a normal-operation trigger that crashes or hangs unmodified clients; high = wrong client-visible semantics in plausible use, rank fail-stop or hang that one authenticated client or a common condition can trigger, recovery that cannot finish, a panic reachable from network input; medium = edge-case wrong behaviour, resource exhaustion by an authenticated client, missing validation, a test gap on a critical invariant, a script that can destroy data after a plausible mistake; low = minor defect or maintainability problem with a concrete risk, misleading doc; info = observation.',
  'Style: ASD-STE100 (active voice, short sentences, one idea per sentence, exact numbers, paths with line numbers). No filler. Do not name people; refer to commits by hash.',
].join('\n')

const PROBE = {
  type: 'object',
  properties: {
    cid: { type: 'string' },
    reproduced: { type: 'string', enum: ['yes', 'partial', 'no', 'not-attempted'] },
    summary: { type: 'string', description: 'What the test does and what it showed, 3-8 sentences' },
    test_files: { type: 'array', items: { type: 'string' }, description: 'Evidence paths under ' + DIR + '/probes/<cid>/' },
    command: { type: 'string' },
    key_output: { type: 'string', description: 'The decisive output lines, at most 40 lines' },
    claim_corrections: { type: 'string', description: 'What the probe showed that differs from the canonical issue text; empty if nothing' },
    severity_opinion: { type: 'string', enum: ['critical', 'high', 'medium', 'low', 'info'] },
  },
  required: ['cid', 'reproduced', 'summary', 'test_files', 'command', 'key_output', 'claim_corrections', 'severity_opinion'],
}

const ISSUE = {
  type: 'object',
  properties: {
    cid: { type: 'string' },
    title: { type: 'string', description: 'At most 120 characters' },
    severity: { type: 'string', enum: ['critical', 'high', 'medium', 'low', 'info'] },
    severity_note: { type: 'string', description: 'Why this severity; required when it differs from the cluster severity' },
    category: { type: 'string' },
    locations: { type: 'array', items: { type: 'string' }, description: 'HEAD path:line, verified by you in code; main location first' },
    description: { type: 'string', description: 'The defect, precisely, 3-10 sentences' },
    failure_scenario: { type: 'string', description: 'Trigger, state, wrong outcome; who can trigger it' },
    evidence: { type: 'string', description: 'Code facts with path:line; C++ reference file and function where relevant' },
    known: { type: 'string', description: '"new" or the known-issue reference and its HEAD state' },
    verification: { type: 'string', description: 'How members were verified (lenses, judges) and the corrections that changed the claim' },
    members: { type: 'array', items: { type: 'string' } },
  },
  required: ['cid', 'title', 'severity', 'severity_note', 'category', 'locations', 'description', 'failure_scenario', 'evidence', 'known', 'verification', 'members'],
}

const FIX = {
  type: 'object',
  properties: {
    cid: { type: 'string' },
    title: { type: 'string' },
    priority: { type: 'string', enum: ['now', 'next', 'later'], description: 'now = before any further live trial or G5 work (data safety, security, CI red, client crash or hang, rank fail-stop by one client); next = within the G5 cycle; later = backlog' },
    effort: { type: 'string', enum: ['S', 'M', 'L', 'XL'], description: 'S < 0.5 day, M 0.5-2 days, L 2-5 days, XL > 5 days' },
    approach: { type: 'string', description: 'The concrete change: functions, types, logic, ordering, error values. Enough for an implementer to start.' },
    files: { type: 'array', items: { type: 'string' } },
    repro_test: { type: 'string', description: 'The test that fails at HEAD and passes after the fix; reference the probe test when one exists' },
    regression_tests: { type: 'string' },
    compat_risk: { type: 'string', description: 'Wire, WAL/checkpoint/on-disk, client-visible and rolling-upgrade risk; "none" if none' },
    alternatives: { type: 'string', description: 'Other designs and their tradeoffs; why the recommendation wins' },
    owner_decision: { type: 'string', description: 'A decision the owner must take first, or empty' },
    depends_on: { type: 'array', items: { type: 'string' }, description: 'cids that must land first' },
    commit_subject: { type: 'string', description: 'With subsystem prefix: engine:, mds:, store:, msgr:, proto:, monc:, osdc:, auth:, denc:, scripts:, devcluster:, ci:' },
  },
  required: ['cid', 'title', 'priority', 'effort', 'approach', 'files', 'repro_test', 'regression_tests', 'compat_risk', 'alternatives', 'owner_decision', 'depends_on', 'commit_subject'],
}

const CHUNK = {
  type: 'object',
  properties: {
    issues: { type: 'array', items: ISSUE },
    fixes: { type: 'array', items: FIX },
    regroup: { type: 'array', items: { type: 'string' }, description: 'Suggested splits or merges of clusters, with reasons; empty if none' },
  },
  required: ['issues', 'fixes', 'regroup'],
}

const SUMMARY = {
  type: 'object',
  properties: {
    area: { type: 'string' },
    assessment: { type: 'string', description: '2-4 paragraphs: what is sound, what is risky, how severe overall' },
    strengths: { type: 'array', items: { type: 'string' }, description: 'Concrete strengths with path references' },
    test_assessment: { type: 'string', description: 'What the tests of this area prove and miss' },
    fix_order: { type: 'string', description: 'Order of the fixes in this area with reasons and cross-area dependencies (by cid)' },
  },
  required: ['area', 'assessment', 'strengths', 'test_assessment', 'fix_order'],
}

const CROSS = {
  type: 'object',
  properties: {
    dimensions: {
      type: 'array',
      items: {
        type: 'object',
        properties: {
          key: { type: 'string', description: 'X01 ... X08' },
          title: { type: 'string' },
          assessment: { type: 'string', description: '2-4 paragraphs; cite canonical issues by cid' },
          key_issues: { type: 'array', items: { type: 'string' }, description: 'cids, most severe first' },
          sound: { type: 'array', items: { type: 'string' }, description: 'What holds in this dimension, with path references' },
        },
        required: ['key', 'title', 'assessment', 'key_issues', 'sound'],
      },
    },
    themes: { type: 'array', items: { type: 'string' }, description: 'Systemic themes that explain many issues, each with the cids it explains' },
  },
  required: ['dimensions', 'themes'],
}

function probePrompt(p, k) {
  const P = PROBEROOT + '/' + p.cid
  return COMMON + '\n\n' +
    'You are a PROBE ENGINEER. Reproduce canonical issue ' + p.cid + ' ("' + p.title + '") with a deterministic offline test at HEAD.\n' +
    'First read the cluster entry for ' + p.cid + ' in ' + DIR + '/synthesis/clusters-final.json and the full text of each member finding in ' + DIR + '/findings-slim.jsonl. Hint: ' + (p.hint || 'none') + '\n\n' +
    'Setup, exactly:\n' +
    '  P=' + P + '\n' +
    '  rm -rf "$P" && mkdir -p "$P" && cp -a ' + HEADDIR + '/. "$P"/ && rm -f "$P/.env"\n' +
    '  export CARGO_TARGET_DIR=/mnt/workspace/rust-mds/target-claude-ultra-review/cargo-probe-' + k + '\n' +
    '  mkdir -p ' + DIR + '/probes/' + p.cid + '\n' +
    'Work only inside "$P" and ' + DIR + '/probes/' + p.cid + '/. Other probe agents share the Cargo target directory; "Blocking waiting for file lock" is normal, wait for it.\n\n' +
    'Write the smallest test that shows the defect. Prefer an integration test crates/<crate>/tests/ultra_probe_' + p.cid.toLowerCase().replace(/[^a-z0-9]/g, '_') + '.rs through the public API. The rmds package (crates/mds) has no library target: for its code, add a #[cfg(test)] mod to the relevant source file in YOUR COPY only, or reuse its existing test helpers (crates/mds/src/test_runtime.rs, test_backend.rs). Assert the CORRECT behaviour, so the test fails at HEAD in a way that shows the defect (assertion text, panic message, fatal error value, rejected restore). For a panic or a fail-stop, show it explicitly (for example std::panic::catch_unwind, or the fatal error the daemon returns). Do not change production code. Tests must be offline: no network except 127.0.0.1 sockets the test opens itself on port 0.\n' +
    'Run with: cd "$P" && timeout 1500 cargo test --offline -p <package> <filter> -- --nocapture 2>&1 | tail -n 400 > ' + DIR + '/probes/' + p.cid + '/probe-run.log ; then read that log. Iterate on compile errors.\n' +
    'Evidence: copy every file you added or changed into ' + DIR + '/probes/' + p.cid + '/ (keep the file names), and write the diff: cd ' + PROBEROOT + ' && diff -ruN --exclude=target ' + HEADDIR + '/crates "$P/crates" > ' + DIR + '/probes/' + p.cid + '/probe.diff || true\n' +
    'If an offline reproduction is not feasible in about 40 minutes of work, stop and return "not-attempted" with the reason. If the test passes at HEAD (no defect), return "no" and explain; that is a valuable result. Report honestly: the probe exists to catch false findings.'
}

function chunkPrompt(area, cids) {
  return COMMON + '\n\n' +
    'You are an AREA EDITOR for area "' + area.key + '" (' + area.title + '). Your canonical issues: ' + cids.join(', ') + '.\n' +
    'For each cid: read its cluster entry in synthesis/clusters-final.json, every member finding in findings-slim.jsonl (with verifier notes and corrections), and every proposal in proposals.jsonl whose finding_ids include a member. Then read the code at each location you will cite and confirm it at HEAD.\n' +
    'Probes (offline reproduction tests) run in parallel for these cids: ' + (area.probes.length ? area.probes.join(', ') : 'none') + '. Their evidence will be in ' + DIR + '/probes/<cid>/ (ultra_probe_*.rs or a probe.diff). Reference the planned probe test in repro_test as "probe <cid>" when it exists for your cid; do not wait for it.\n\n' +
    'Tasks:\n' +
    '1. Write one canonical issue per cid (ISSUE schema). Use the verifiers\' corrected facts over the reviewer\'s where they differ. State severity on the shared scale; you may change the cluster severity by one level with a reason in severity_note. State who can trigger the issue. For P0 constants follow the owner rules.\n' +
    '2. Write ONE merged fix proposal per cid (FIX schema). Start from the member proposals, keep the best design, merge compatible parts, resolve conflicts with a recommendation, list rejected alternatives with tradeoffs. Keep the smallest correct change. The reproduction test comes first. Keep wire and on-disk compatibility, the day-one hooks (design/minimum-feature-set.md 5.1) and the client invariants (section 7). When the right long-term fix lifts a P0 constant, propose the interim safe behaviour now and name the owning gate.\n' +
    '3. In regroup, list clusters you think should be split or merged (also with cids outside your chunk), with reasons.\n' +
    'Return the structured result.'
}

function summaryPrompt(area, chunkOut, units) {
  const brief = []
  chunkOut.forEach(c => { if (c) { c.issues.forEach(i => brief.push(i.cid + ' [' + i.severity + '] ' + i.title)); c.fixes.forEach(f => brief.push('  fix ' + f.cid + ' priority ' + f.priority + ' effort ' + f.effort + ': ' + f.title + (f.depends_on && f.depends_on.length ? ' (after ' + f.depends_on.join(', ') + ')' : ''))) } })
  return COMMON + '\n\n' +
    'You are the AREA SUMMARY WRITER for area "' + area.key + '" (' + area.title + '). The canonical issues and fixes of this area are listed below. Read the per-unit reviews that cover this area for their strengths, risk summaries and test assessments: ' + units.map(u => DIR + '/raw/' + u + '.json').join(', ') + ' (read only the strengths, risk_summary, test_assessment and files_read fields; findings are already merged). Check claims of strength in code before you repeat them; do not repeat a strength that a canonical issue contradicts.\n' +
    'Write: the area assessment (2-4 paragraphs, concrete, with cids), strengths (with path references), the test assessment, and the fix order (with reasons and cross-area dependencies).\n\n' +
    'Canonical issues and fixes of this area:\n' + brief.join('\n')
}

function crossPrompt(dims) {
  return COMMON + '\n\n' +
    'You are the CROSS-CUTTING WRITER. Round 1 of the review ran eight cross-cutting dimensions. Their full reviews are in ' + DIR + '/raw/X01.json ... X08.json (read strengths, risk_summary, test_assessment; their findings are merged into canonical issues). The canonical issues are in synthesis/clusters-final.json (cid, title, area, severity, members). Map each dimension to the canonical issues that matter for it (a cid can serve several dimensions) and write the assessment for each dimension. Verify any statement of soundness in code. Then list the systemic themes that explain many issues (for example "the daemon converts per-client protocol errors into rank fail-stop"), each with its cids.\n\n' +
    'Dimensions:\n' + dims.map(d => d.key + ': ' + d.title).join('\n')
}

function chunk(xs, n) { const out = []; for (let i = 0; i < xs.length; i += n) out.push(xs.slice(i, i + n)); return out }

const areas = args.areas
const probes = args.probes
const dims = args.dims

phase('Probe')
log('Probes: ' + probes.length + '; areas: ' + areas.length + '; chunks of at most 8 issues')
const probeP = parallel(probes.map((p, i) => () => agent(probePrompt(p, i % 4), { label: 'probe:' + p.cid, phase: 'Probe', schema: PROBE })))

const areaP = pipeline(areas,
  a => parallel(chunk(a.cids, 8).map((cids, j) => () => agent(chunkPrompt(a, cids), { label: 'chunk:' + a.key + '#' + (j + 1), phase: 'Area chunks', schema: CHUNK }))),
  (chunks, a) => agent(summaryPrompt(a, chunks, a.units), { label: 'summary:' + a.key, phase: 'Area summaries', schema: SUMMARY }).then(s => ({ area: a.key, chunks: chunks, summary: s })))

const crossP = agent(crossPrompt(dims), { label: 'cross-cutting', phase: 'Cross-cutting', schema: CROSS })

const done = await parallel([() => probeP, () => areaP, () => crossP])
const probeRes = done[0] || []
const areaRes = done[1] || []
const crossRes = done[2]
const rep = probeRes.filter(Boolean).reduce((m, p) => { m[p.reproduced] = (m[p.reproduced] || 0) + 1; return m }, {})
log('Probe outcomes: ' + JSON.stringify(rep))
return { probes: probeRes, areas: areaRes, cross: crossRes }
