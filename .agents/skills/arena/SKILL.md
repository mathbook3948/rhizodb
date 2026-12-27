---
name: arena
description: "Spawn N parallel candidates at the same task, pick a base, graft the strongest parts of the losers into it. Use for /arena, 'arena this', 'throw it in the arena', or when one attempt at a non-trivial artifact would lock in the wrong shape."
disable-model-invocation: true
---

# Arena

Sibling skills named in bold, such as the **how** skill, live next to this one. To run one, read `../<name>/SKILL.md` (relative to this `SKILL.md`'s directory) and follow it, and treat a `/name` in these steps the same way. Principles are `../principles/<name>.md`. Do not rely on an agent-specific skill-invocation tool.

Open a task checklist (using your agent's todo/plan tool if available, otherwise a markdown checklist in your notes or reply) with one entry per phase (Frame, Fan out, Cross-judge, Pick, Graft, Verify) before launching anything.

## Phase A: Frame

Every candidate gets the same prompt, so the prompt is the contract.

1. State the artifact each candidate is producing.
2. Derive the rubric, 3-6 concrete gradeable criteria for what success looks like on *this* task. It is the picker's tool in Phase D. Candidates only see the task.
3. Pick the runners. Default to two runners on a balanced, default-tier coding model (in Claude Code, `sonnet`). Use a high-capability reasoning model (in Claude Code, `opus`) for the runners only when the arena settles a major design decision or a security-sensitive change. Diversity comes from independent contexts, so no runner sees another's work. If a configured runner cannot run or drops out and leaves fewer than two runners, add replacement runners (on a remaining runner's model or the parent model) until there are two, unless the task explicitly asks for one. Say which runner was replaced or dropped. Spawn more runners when the arena covers multiple design directions, and give each runner one direction to pursue. Pick each subagent's model tier per the Subagents section of the **rigor-mode** skill.
4. Give each candidate its own output location (a git worktree where possible, otherwise `/tmp/arena-<slug>/candidate-<n>/`), per the **separate-before-serializing-shared-state** principle.

## Phase B: Fan out

Spawn all N subagents in parallel when your agent supports parallel subagents. Otherwise, run each candidate sequentially in a fresh-context subagent in its own output location. Only if subagents are unavailable altogether, run each candidate sequentially in the same context in its own output location without reading prior candidates, and note the reduced independence in the synthesis output. Give each candidate the task, the path to the shared grounding, its own output path, and instructions to produce the artifact and a short rationale naming the alternatives it considered and what it rejected.

If a candidate produces no output, proceed with N-1 and note the dropout.

## Phase C: Cross-judge

After all Phase B candidates complete, spawn one read-only judge (in Claude Code, `subagent_type: "Explore"`, told not to edit files) in a fresh context that wrote no candidate. Prefer a judge from a different model family than the parent's (never treat an `auto` or parent-inherited model as a cross-family judge). If no model from another family can run, skip the judge, pick the base alone in Phase D, and state in the synthesis note that Phase C skipped the judge and why. If the parent's model family is unknown, run the fresh read-only judge on a default-tier coding model (high-capability reasoning model when the arena settles a major design decision or a security-sensitive change) and note that the family check did not run. (If subagents are unavailable altogether, do not run a separate judge; pick the base alone in Phase D using a strict criterion-by-criterion scoring pass before reading the candidates' rationales, and note both the skipped judge and reduced independence in the synthesis output.) It sees the rubric and the candidates by path label, scores each criterion, and recommends a base with rationale. It runs in parallel with your reading in Phase D when supported. Don't spawn it while candidates are still writing.

## Phase D: Pick a base

Read every candidate end to end before picking. Score each against the rubric criterion by criterion, not on holistic feel, and compare with the cross-judge when Phase C ran one. Agreement on the base confirms the pick. Disagreement means one of you is biased or the rubric was ambiguous. Read both rationales before deciding.

Pick the base a future maintainer can extend most easily without breaking invariants. When two feel tied, prefer the cleaner boundary or smaller API, per the Laziness Protocol.

## Phase E: Graft

Walk each losing candidate once more for what is worth porting into the base, usually one or two things per candidate, not most of it. Fold each graft in by hand, per the **redesign-from-first-principles** principle, so the result stays coherent under one mental model. Don't paste mechanically.

If the candidates converge on one shape, that is strong agreement. Note it and ship the consensus shape. No graft is needed. If they wildly diverge, Phase A was under-specified. Reframe and re-run rather than averaging the divergence.

## Phase F: Verify

Verify the synthesized artifact like any other output, per the **prove-it-works** principle. If verification finds a problem the arena missed, either Phase A was wrong (re-frame and re-run) or a candidate caught it and you missed the graft (go back to Phase E). Don't paper over it.

## Outputs

One synthesized artifact, with a short synthesis note alongside naming the base and why, the cross-judge's verdict or that Phase C skipped the judge, each graft with its source candidate, what was rejected and why, any convergence or dropouts, any reduced independence if candidates or the judge ran in the same context, and the verification result.
