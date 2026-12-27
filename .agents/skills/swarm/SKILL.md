---
name: swarm
description: "Fan out N parallel workers, drain them, and return one report. Use for /swarm, 'swarm this', or parallel coverage, races, gauntlets, and exploration."
disable-model-invocation: true
---

# Swarm

Sibling skills named in bold, such as the **how** skill, live next to this one. To run one, read `../<name>/SKILL.md` (relative to this `SKILL.md`'s directory) and follow it, and treat a `/name` in these steps the same way. Principles are `../principles/<name>.md`. Do not rely on an agent-specific skill-invocation tool.

## Start

Open a task checklist (using your agent's todo/plan tool if available, otherwise a markdown checklist in your notes or reply) with one entry per phase before launching anything.

1. Frame
2. Fan out
3. Aggregate
4. Report

## Phase A: Frame

1. State the done predicate and the artifact or report the swarm must return.
2. Choose the shape. Partition into slices, race N workers on identical briefs, or mix both. For a race or mixed shape, declare `first pass`, `rank all`, or `best-of` before spawning.
3. Run workers on a balanced, default-tier coding model (in Claude Code, `sonnet`). Use a high-capability reasoning model (in Claude Code, `opus`) only for a lane that reviews security-sensitive code. For a race between approaches, name each arm up front. Pick each subagent's model tier per the Subagents section of the **rigor-mode** skill.
4. Give each worker its own writable output when it writes. When workers verify or measure commits, each brief names the exact SHAs. A measurement brief also names the method (sample count, what one sample is, order). The worker records both in its result.

## Phase B: Fan out

Spawn all N workers in parallel when your agent supports parallel subagents. Otherwise, run them sequentially in fresh-context subagents with separate outputs. Only if subagents are unavailable altogether, run the slices sequentially in the same context with separate outputs, and note the reduced independence in the report (for independent verification gates such as Shipping, do not self-issue a PASS). Use a tool-capable subagent (in Claude Code, `subagent_type: "general-purpose"`) and the step 3 model tier. A worker that writes, builds, or runs the app gets an isolated git worktree (in Claude Code, `isolation: "worktree"`) so workers never share a checkout, ports, or data dir. A read-only worker uses a read-only subagent (in Claude Code, `subagent_type: "Explore"`) and is told not to edit files.

When a worker must start from a non-default branch or commit, name it in the brief and tell the worker to check it out first.

Every brief stands alone. Include the goal, scope, exact slice or race arm, how to verify, and what to report. Reports use `PASS`, `ISSUES`, or `BLOCKED` with evidence. A worker that can prove a defect reports `ISSUES` and lists every issue it can prove, not only the first.

If a worker drops out, proceed with N-1 and note it.

## Phase C: Aggregate

Read the terminal results. Drop a result that does not record the SHAs and method its brief names, and respawn that worker once. After a second miss, record a gap. A gap does not count as a pass. For coverage, every required slice needs a result. For a race, apply the selection rule declared up front. Use first pass, rank all, or best-of. Do not paste raw worker dumps.

## Phase D: Report

Return one consolidated in-chat report with a result table, issue one-liners, gaps or dropouts, any reduced independence if workers ran in the same context, and the race rule when used.
