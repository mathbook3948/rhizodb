---
name: reflect
description: "Mine the current session for durable learnings with three parallel reviewers, then route each to a concrete skill edit for approval. Use for /reflect, or when a long task landed and the recipe should be captured so the next run does not repeat the same mistakes."
disable-model-invocation: true
---

# Reflect

Sibling skills named in bold, such as the **how** skill, live next to this one. To run one, read `../<name>/SKILL.md` (relative to this `SKILL.md`'s directory) and follow it, and treat a `/name` in these steps the same way. Principles are `../principles/<name>.md`. Do not rely on an agent-specific skill-invocation tool.

Mine the current conversation for durable learnings, then route them into skill edits.

Invoke when the user says "reflect" or "/reflect". Skip when the conversation is trivial, off-topic, or already covered by an existing skill the parent followed correctly. One-offs are not learnings.

## 1. Locate the active transcript

Before fanning out, check whether a session transcript is available via a user-provided path, `$AGENT_TRANSCRIPTS_DIR`, or a known local store such as Claude Code's `~/.claude/projects/<slug>/` (where `<slug>` is the workspace path with each `\`, `/`, `:`, and `.` changed to `-`). Read only this workspace's folder. Globbing across `~/.claude/projects/*/` crosses workspace boundaries and reads private chats from unrelated projects.

```bash
transcript_dir="${AGENT_TRANSCRIPTS_DIR:-$HOME/.claude/projects/<slug>}" # or a user-provided path
[ -d "$transcript_dir" ] && ls -t "$transcript_dir"/*.jsonl | head -5
```

When using a local JSONL transcript folder, the newest file directly in it is usually the current session, and `<session>/subagents/` holds its subagent transcripts (if any). Confirm the pick by checking that the file contains the conversation's opening user prompt. If no transcript store exists or none matches, pass a tight digest of the current session instead.

## 2. Spawn three reviewers in parallel

When parallel subagents are supported, launch three tool-capable subagents with MCP access in parallel (in Claude Code, `subagent_type: "general-purpose"` and `sonnet`, not the read-only `Explore` type, which lacks MCP access). Otherwise, run the three lenses sequentially in fresh-context subagents. Only if subagents are unavailable altogether, run the three lenses sequentially in the current context (keeping each lens's notes separate before synthesis) and note the reduced independence in the summary. Each brief says not to edit files. Pick each subagent's model tier per the Subagents section of the **rigor-mode** skill.

| Lens | Prompt template |
|---|---|
| Judgment | `references/judgment-reviewer.md` |
| Tooling | `references/tooling-reviewer.md` |
| Divergent | `references/divergent-reviewer.md` |

Pass each template verbatim, substituting the transcript path or digest where marked. Reviewers return findings in their final reply.

## 3. Synthesize

Launch one tool-capable subagent (in Claude Code, `subagent_type: "general-purpose"` and `sonnet`) to spot-verify citations through MCP when available (otherwise perform the synthesis pass cleanly in the current context). Pass `references/synthesizer.md` verbatim, with each reviewer's full output inlined where marked. It returns an Accepted / Rejected / Backlog list.

## 4. Structural enforcement check

Move any Accepted item that a lint rule, script, metadata flag, or runtime check would enforce more reliably to Backlog. See the **encode-lessons-in-structure** principle.

## 5. Apply

Present the synthesizer's full Accepted / Rejected / Backlog output and wait for explicit approval before applying any Accepted edit. The user picks the subset and may redirect routings. Skill changes affect every future agent that loads them. Do not auto-apply.

File each Backlog item to your backlog tracker without waiting, or list it for the user when there is none. Only the Accepted list waits for approval.

Never edit a skill under `plugins/cache/`. Before approval, show its local destination (for example, `.claude/skills/<skill>/`, `~/.claude/skills/<skill>/`, or your agent's project/user skill directory). After approval, copy the skill folder there and edit the copy. Never open a PR or push.

Follow each approved row's Routing exactly:

- Trivial existing-skill edit (a one-line bullet, a tightened sentence, a stale fact corrected): the parent does it directly.
- Substantive existing-skill edit (a new section, a new pattern table, more than ~10 lines): run the authoring playbook (`../rigor-mode/playbooks/authoring-a-skill.md`): draft, test, iterate.
- `tune description: <skill path>` (the skill exists but didn't trigger when it should have): rewrite the description per that playbook so the trigger leads, then check it against the transcript's wording.
- `new skill: <kebab-name>`: create it through that playbook. Do not invent the shape ad hoc.

If your environment ships a SKILL.md validator, run it on every touched skill before declaring done.

## 6. Summarize for the user

Short list, no preamble:

- Edits applied: `<skill path>`. What changed, one line each.
- New skills created: `<skill path>`. One line each (rare).
- Backlog filed to the tracker: `<issue title>` (`<tags>`). One line each.
- Dropped: one line per rejected finding + reason from the synthesizer.
