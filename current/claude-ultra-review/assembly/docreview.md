Nine independent agents reviewed the assembled documents on 2026-11-29 (workflow `wf_d82d0491-40a`). Eight agents checked the entries of 50 critical and high issues against the code. They covered all critical and high issues except UR-007 and UR-015, which the orchestrator checked by code reading (section 7.4). One agent checked the hand-written sections, the numbers, the procedure and the tools.

| Result | Entries |
|---|---:|
| Review entry accurate | 19 |
| Review entry with minor errors | 31 |
| Review entry with major errors, or not a defect | 0 |
| Fix entry actionable as written | 39 |
| Fix entry that needed changes | 11 |

The entry reviewers found 111 text errors: wrong line numbers, test names and lists, and imprecise mechanisms or triggers. Each correction names its evidence in the code. The orchestrator applied all 111 through `current/claude-ultra-review/assembly/corrections.json`. No second check of these corrections ran: the orchestrator stopped it as outside the scope of the task. The severities stay as the area editors set them. One reviewer proposes critical for [UR-035](#ur-035) (now high): with a supported `max_xattr_size` setting, the MDS acknowledges a cap flush and drops its xattr blob. The owner decided to keep high (2026-11-29).

The process reviewer found 38 problems in the hand-written text and the tools: 1 must-fix, 15 should-fix and 22 nits. The must-fix: the tracker order follows only the hard dependencies, but the editors wrote more order rules in the fix entries and the Order paragraphs. `ultra_fix_proposal.md` section 4 now lists the known rules. The orchestrator fixed the other problems in the text. The full review result is in `current/claude-ultra-review/assembly/docreview-result.json`.
