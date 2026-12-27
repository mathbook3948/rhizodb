### Session pickup

**You own the resume point. Read the prior trail, don't redo it.**

1. Locate the prior trail. Use a transcript path provided by the user, `$AGENT_TRANSCRIPTS_DIR`, or a known local store such as Claude Code's `~/.claude/projects/<slug>/<session>.jsonl` (where `<slug>` is the workspace path with each `\`, `/`, `:`, and `.` changed to `-`). Read only this workspace's folder. Globbing across `~/.claude/projects/*/` crosses workspace boundaries and reads private chats from unrelated projects. Or resume from a pushed branch, PR, or saved notes when transcripts are unavailable. Read the metadata overview and last messages first, then scan back for the decision points. Parse a long transcript in a subagent when available and keep the reduced timeline in the main thread (the **guard-the-context-window** principle). Pick each subagent's model tier per rigor-mode's Subagents section.
2. Reconstruct operational state. The branch and worktree, what already landed (`git log`, `git diff` against the base), the open todos, the decisions made. The prior trail is authoritative input. Resist the bias to re-derive it.
3. Diff done vs pending. Compare what shipped against what was planned, name the resume point, do not re-run the prior repro or redo completed work. A "let me verify from scratch" pass means you're treating the trail as untrustworthy when it's authoritative.
4. Route the remaining work to the matching playbook and pick the verdict: continue the execution, ship a finished recommendation, ratify or override a prior conclusion, or postmortem a failed run. The pickup playbook ends here. The routed playbook owns the rest.
5. Verify the inherited claims against the original goal on the real artifact (the **prove-it-works** principle). A passing prior self-report is not the proof.

**Reply:** where the prior agent stopped, what you inherited vs redid (ideally nothing redone), the resume point, and the outcome.
