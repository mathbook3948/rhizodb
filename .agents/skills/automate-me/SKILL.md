---
name: automate-me
description: "Use for \"automate me\", \"create/update/refresh my -mode skill\", \"turn/capture my preferences or working style into a skill\", or wanting agents to follow how the user works. Drafts or revises a personal -mode skill via the skill-authoring playbook + unslop, optionally pulling fresh evidence from recent transcripts."
disable-model-invocation: true
---

# Automate me

Sibling skills named in bold, such as the **how** skill, live next to this one. To run one, read `../<name>/SKILL.md` (relative to this `SKILL.md`'s directory) and follow it, and treat a `/name` in these steps the same way. Principles are `../principles/<name>.md`. Do not rely on an agent-specific skill-invocation tool.

A guided flow for turning the user's working conventions into a skill agents will follow. The output is one `-mode` skill tailored to them (e.g. `jay-mode`, `priya-mode`).

This skill orchestrates three others: an inline mining pass (see step 1), the skill-authoring playbook (`../rigor-mode/playbooks/authoring-a-skill.md`), and the **unslop** skill (prose discipline). It sequences them. It doesn't replace them.

## Flow

### 0. Check for an existing skill

Look for `*-mode/SKILL.md` in your agent's project-local or global skill directories (for example, `.claude/skills/` or `~/.claude/skills/` in Claude Code; `.agents/skills/` in Antigravity) matching the user's handle. If one exists, confirm intent with your agent's structured question tool if available (or plain-text options in chat), unless they already said "update my skill" or similar:

- Update the existing skill (default for repeat runs)
- Start fresh (rare, ask why before doing it)

Update mode changes the rest of the flow:
- Step 1 mines only history since the skill was last edited (`git log -1 --format=%cI <path>`).
- Step 2 asks what's changed or missing, not what to capture from zero.
- Step 4 edits the existing file in place. Preserve sections the user hasn't contradicted. Revise ones with new evidence. Add new sections only for genuinely new rules.

### 1. Mine their history

When transcripts are available, locate the active workspace's transcript folder before fanning out: check a user-provided path, `$AGENT_TRANSCRIPTS_DIR`, or a known local store such as Claude Code's `~/.claude/projects/<slug>/` (where `<slug>` is the workspace path with each `\`, `/`, `:`, and `.` changed to `-`). Use only that path. Don't glob across `~/.claude/projects/*/` unless the user asks for a personal skill drawn from every project. That crosses workspace boundaries and reads private chats from unrelated projects. If no transcript store exists, skip mining and rely on step 2 (asking the user directly).

Survey recent agent conversations within that scope for recurring patterns. When parallel subagents are supported, run multiple across slices of history (e.g. last 2-4 weeks, split into 3 slices so each has enough material); otherwise scan sequentially. Pick each subagent's model tier per the Subagents section of the **rigor-mode** skill. Each slice mining subagent reads transcripts from the workspace-scoped path the parent provides, looks for the signals below, and returns a short structured list of patterns it saw with evidence pointers. Default signals worth hunting:

- Response preferences (length, tone, format, "dumb it down" corrections)
- Delegation habits (subagents, models, specialized workflows, parallelism)
- Verification posture (what "done" means, unit tests vs live repro, reviewers)
- Code and prose discipline (style, principles cited, lint/format tools)
- Process conventions (worktrees, commits, PRs, review/merge tooling)
- Meta preferences (fixing skills mid-task, proposing new ones)

Cross-check across slices before elevating a signal. Patterns seen in 2+ slices are high-confidence. Lone signals are weak and usually get dropped.

### 2. Ask the user directly

Mining misses intent that hasn't come up yet. Use your agent's structured question tool (for example, `AskUserQuestion` in Claude Code) if available, rather than asking the user to type from scratch. When unavailable or in non-interactive runs, ask concise numbered multiple-choice questions in plain text.

Shape: one or two questions with 2-4 options each, multi-select for category questions. Start broad ("Which areas matter most?"), then follow up on selected areas with specific options. After the structured rounds, one free-form chat question catches anything the options missed.

Don't dump 20 questions.

### 3. Cluster findings

Group the combined signals into sections. Common ones (use only what applies):

- **Response style**: length, tone, format.
- **Autonomy**: how much to do without asking, MCP tool use.
- **Understand first**: which skills to reach for when scoping or investigating a change.
- **Subagents**: default, parallelism, model-to-task, specialized workflows.
- **Prose / code discipline**: principles, lint tools, style guides.
- **Review and verify**: repro posture, verification skills, live-testing tools.
- **Process**: git worktrees, commits, PRs, review/merge tooling.
- **Skills**: skill-authoring habits, fix-the-skill-first, proposing new skills.

The **rigor-mode** skill shows the shape. Read it for granularity. Don't copy its content. The user's rules are not the same as rigor-mode's.

### 4. Draft the skill

Author the skill per the skill-authoring playbook. Placement:

- Path: keep an existing mode skill where it is. For a new mode, place it at `<skills-dir>/<handle>-mode/SKILL.md` in your agent's project-local or global skill directory (for example, `.claude/skills/` or `~/.claude/skills/` in Claude Code; `.agents/skills/` in Antigravity). Keep the directory flat (`skills/<name>/SKILL.md`); do not nest it under a category folder.
- Handle: the user's first name or chosen identifier.
- Frontmatter `description`: trigger on their name + `/<handle>-mode` + "work in their style", not on generic keywords like "write code" or "review PR".
- Frontmatter formatting: keep `description` as one YAML scalar. Quote it or use `description: >-` with indented continuation lines when punctuation or wrapping requires it.
- Frontmatter `disable-model-invocation: true` by default (for agents that support it, such as Claude Code and Antigravity; agents that do not interpret it ignore unknown fields). Opt out only if the user explicitly wants their mode to apply on every turn.

### 5. Iterate on prose

Apply the **unslop** skill and the authoring playbook's writing rules to every line.

Show the draft to the user and take feedback. Expect multiple iterations. Cut ruthlessly. A mode skill is not a manual.

### 6. Land it

Work in a worktree off main. Commit and open a PR. Don't push to main directly.

## Guardrails

- **Don't overfit to one conversation.** A preference stated once and contradicted another time is noise. Require multiple instances before codifying it.
- **Don't be clever.** Restating other skills' contents, inventing metaphors, or writing "poetic" prose for an agent reader is cost without benefit. Keep it operational.
- **Reference, don't inline.** Other skills the user relies on should appear as path references, not pasted excerpts. Same for any principle docs they maintain elsewhere.
- **Keep sections minimal.** Only add a section if the user has a specific, non-default rule there. "Communicate clearly" is not a section. "Short paragraphs. Tables when comparing options. Bullets only when items are genuinely parallel." is.
- **Name conventions generic.** Use "the user" or "the human" in imperatives, not the author's first name.
- **Don't force symmetry.** If a user has no process rules worth writing down, skip the Process section entirely.

## Evaluation

A `-mode` skill is subjective output. A test/iterate benchmark loop isn't useful here. Vibe-check with the user: does it read like them? Did it miss anything? Then ship.

Run a description-optimization loop only if the skill's trigger accuracy turns out to be a problem in practice.

## When not to use

- User wants a task-specific skill (not working conventions): the authoring playbook alone, no mining required.
- User wants to capture one narrow workflow (e.g. "how I write commit messages"). That's a regular skill, not a mode skill.

