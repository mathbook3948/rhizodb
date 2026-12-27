---
name: how
description: "Use for \"how does X work\", code walkthroughs before changing something, and placement / ownership / layering questions (\"where should this live\", \"which package owns this\", \"is this the right layer\"). Explains subsystem architecture, runtime flow, onboarding mental models. Use why for motivation."
disable-model-invocation: true
---

# How

Sibling skills named in bold, such as the **how** skill, live next to this one. To run one, read `../<name>/SKILL.md` (relative to this `SKILL.md`'s directory) and follow it, and treat a `/name` in these steps the same way. Principles are `../principles/<name>.md`. Do not rely on an agent-specific skill-invocation tool.

Explore the codebase to answer "how does X work?" questions. Produce architectural explanations at the level of a senior engineer onboarding onto a subsystem, enough to build a working mental model, not so much that it reads like annotated source code.

When subagents are available, every spawn is a read-only subagent (in Claude Code, `subagent_type: "Explore"`), with a brief that says not to edit files. Explorers and explainers run on a balanced, default-tier coding model (in Claude Code, `sonnet`). Pick each subagent's model tier per the Subagents section of the **rigor-mode** skill. If subagents are unavailable altogether, explore each angle and synthesize sequentially in the current context, and note that exploration and synthesis ran in the same context (reduced independence).

## 1. Assess complexity

If the scope is ambiguous, state your interpretation and explore. The user can redirect.

- **Simple** (a single module, a small utility, a narrow question such as "how does function X work"): no explorers. Spawn one explainer that explores and explains in one pass, built from `references/explainer-prompt.md` without the explorer-findings section. Go to step 4.
- **Complex** (a subsystem spanning multiple files or services, a cross-cutting feature, a full architectural overview): go to step 2.

When in doubt, take the simple path.

## 2. Explore (complex only)

Decompose the question into 2 to 4 angles, each a distinct slice of the subsystem. Launch all explorers in parallel when supported. Otherwise, run them sequentially in fresh-context subagents, or (only if subagents are unavailable altogether) sequentially in the current context, noting reduced independence in the output. Pass each explorer `references/explorer-prompt.md` and its angle filled in.

## 3. Synthesize (complex only)

Once all explorers have returned, spawn one explainer with `references/explainer-prompt.md` and every explorer's findings filled in.

## 4. Present

Present the explainer's output. Light edits for clarity or context from the conversation are fine. Do not substantially rewrite it.

## Output format

The explanation uses the sections defined in `references/explainer-prompt.md`, dropping any that do not apply: Overview, Key Concepts, How It Works, Where Things Live, Gotchas.
