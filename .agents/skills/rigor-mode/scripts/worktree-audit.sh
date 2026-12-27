#!/usr/bin/env bash
# Read-only worktree prune audit. Classifies every git worktree by size, merge
# state, uncommitted work, remote/PR state, and (when a transcripts directory is
# available) the most recent agent session that operated in it. Emits a table
# sorted by size with a suggested bucket. Never deletes anything; deletion stays
# a human-gated step in the playbook. Note: "safe" only checks git-tracked and
# non-ignored untracked files; gitignored files (e.g. .env, local DBs, build
# caches) are still deleted when a worktree is removed.
#
# Usage: worktree-audit.sh [-b|--base <ref>] [-t|--transcripts <dir>] [repo-path]
#   repo-path defaults to the current repo.
#   -b sets the ref the MERGED column checks against (e.g. origin/integration).
#   Without it the base is origin/HEAD, then origin/main, then origin/master.
#   origin/HEAD is the remote's default branch, not necessarily the branch PRs
#   merge into; pass -b when they differ.
#   -t sets the session transcripts directory to scan for LAST_CHAT (relative
#   paths resolve from the caller's working directory; errors with exit 2 if
#   missing). Falls back to $AGENT_TRANSCRIPTS_DIR, then to Claude Code's
#   ~/.claude/projects/<slug> if present. When none exists, LAST_CHAT is
#   skipped ("-").
set -u

caller_pwd=$PWD
to_caller_abs() {
	case "$1" in
	/*|[A-Za-z]:/*|[A-Za-z]:\\*) printf '%s' "$1" ;;
	*) printf '%s/%s' "$caller_pwd" "$1" ;;
	esac
}

base=""
transcripts_arg=""
transcripts_explicit=no
while [ $# -gt 0 ]; do
	case "$1" in
	-b|--base) [ $# -ge 2 ] || { echo "error: $1 needs a ref" >&2; exit 2; }; base="$2"; shift 2 ;;
	-t|--transcripts) [ $# -ge 2 ] || { echo "error: $1 needs a directory" >&2; exit 2; }; transcripts_explicit=yes; transcripts_arg="$2"; shift 2 ;;
	-h|--help) sed -n '2,/^set -u/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
	-*) echo "error: unknown option: $1" >&2; exit 2 ;;
	*) break ;;
	esac
done

# Resolve transcript path relative to the caller's cwd before cd "$repo".
if [ "$transcripts_explicit" = yes ]; then
	[ -n "$transcripts_arg" ] || { echo "error: -t needs a directory" >&2; exit 2; }
	transcripts=$(to_caller_abs "$transcripts_arg")
	[ -d "$transcripts" ] || { echo "error: transcripts dir not found: $transcripts_arg" >&2; exit 2; }
	transcripts=$(cd "$transcripts" && pwd -P) || { echo "error: cannot enter transcripts dir: $transcripts_arg" >&2; exit 2; }
elif [ -n "${AGENT_TRANSCRIPTS_DIR:-}" ]; then
	transcripts=$(to_caller_abs "$AGENT_TRANSCRIPTS_DIR")
	if [ -d "$transcripts" ]; then
		transcripts=$(cd "$transcripts" && pwd -P) || true
	fi
else
	transcripts=""
fi

repo="${1:-$(git rev-parse --show-toplevel 2>/dev/null)}"
[ -z "$repo" ] && { echo "not in a git repo; pass a repo path" >&2; exit 1; }
cd "$repo" || exit 1
git rev-parse --git-dir >/dev/null 2>&1 || { echo "error: not a git repo: $repo" >&2; exit 1; }

# Main worktree is the first entry; everything else is a candidate.
main_wt=$(git worktree list --porcelain | awk '/^worktree /{sub(/^worktree /, ""); print; exit}')

if [ -z "$base" ]; then
	for cand in "$(git symbolic-ref --short refs/remotes/origin/HEAD 2>/dev/null)" origin/main origin/master; do
		[ -n "$cand" ] && git rev-parse --verify --quiet "$cand^{commit}" >/dev/null && { base="$cand"; break; }
	done
	[ -z "$base" ] && { echo "error: no base ref (origin/HEAD, origin/main, origin/master all missing); pass -b <ref>" >&2; exit 1; }
	echo "warn: no -b given; MERGED checks against $base" >&2
fi

# The base drives the merge check. The fetch is best-effort (stale is fine for
# a first pass) and runs before the check, since -b may name a branch not
# fetched yet. The explicit refspec creates it even in a single-branch clone.
case "$base" in
origin/*) git fetch origin "+refs/heads/${base#origin/}:refs/remotes/$base" --quiet 2>/dev/null \
	|| echo "warn: could not fetch $base; merged column may be stale" >&2 ;;
esac
git rev-parse --verify --quiet "$base^{commit}" >/dev/null 2>&1 || { echo "error: base ref not found: $base" >&2; exit 1; }

# PR state by branch, fetched once as [{number, state, head, headOid}] with a
# lowercase state (mapping open drafts to "draft"), through gh and jq. Tracks
# whether PR lookup actually succeeded so failures/missing tools never silently
# mark an unverified worktree as safe to delete.
prs=$(mktemp)
trap 'rm -f "$prs"' EXIT
pr_lookup=unavailable
if command -v gh >/dev/null 2>&1 && command -v jq >/dev/null 2>&1; then
	if raw=$(gh pr list --author "@me" --state all --limit 1000 \
		--json number,state,isDraft,headRefName,headRefOid 2>/dev/null); then
		if printf '%s' "$raw" | jq -se '
			length == 1 and
			(.[0] | type == "array" and
				all(.[];
					type == "object" and
					(.number | type == "number" and . == floor and . > 0) and
					(.state | type == "string") and
					((.state | ascii_downcase) as $s | $s == "open" or $s == "closed" or $s == "merged") and
					(.isDraft | type == "boolean") and
					(.headRefName | type == "string") and
					(.headRefOid | type == "string") and
					(.headRefOid | test("\\A[0-9a-fA-F]{40}([0-9a-fA-F]{24})?\\z"))
				)
			)
		' >/dev/null 2>&1; then
			if printf '%s' "$raw" | jq -e '
				[.[] | {
					number,
					state: (if (.state | ascii_downcase) == "open" and .isDraft then "draft" else (.state | ascii_downcase) end),
					head: .headRefName,
					headOid: (.headRefOid | ascii_downcase)
				}]
			' > "$prs" 2>/dev/null; then
				pr_lookup=ok
			else
				pr_lookup=unavailable
				echo "warn: failed to normalize gh pr list output with jq; PR lookup unavailable (merged-by-git worktrees will be marked review)" >&2
			fi
		else
			pr_lookup=unavailable
			echo "warn: gh pr list returned unexpected JSON; PR lookup unavailable (merged-by-git worktrees will be marked review)" >&2
		fi
	else
		echo "warn: gh pr list failed; PR lookup unavailable (merged-by-git worktrees will be marked review)" >&2
	fi
else
	missing=""
	command -v gh >/dev/null 2>&1 || missing="gh"
	command -v jq >/dev/null 2>&1 || missing="${missing:+$missing, }jq"
	echo "info: $missing not found; skipping PR lookup (merged-by-git worktrees will be marked review)" >&2
fi
[ "$pr_lookup" = ok ] || echo "[]" > "$prs"

# Transcripts dir fallback to Claude Code's ~/.claude/projects/<slug>
# (where "\\", "/", ":", and "." become "-").
if [ -z "$transcripts" ]; then
	slug=$(printf '%s' "$main_wt" | sed 's#[\\/:.]#-#g')
	transcripts="$HOME/.claude/projects/$slug"
fi
has_transcripts=no
[ -d "$transcripts" ] && has_transcripts=yes
if [ "$has_transcripts" = no ]; then
	echo "info: no transcripts dir found; skipping LAST_CHAT scan (pass -t or set AGENT_TRANSCRIPTS_DIR)" >&2
fi
search_tool=""
if command -v rg >/dev/null 2>&1; then
	search_tool=rg
elif command -v grep >/dev/null 2>&1; then
	search_tool=grep
fi
now=$(date +%s)

echo "# base: $base"
printf "SIZE\tAGE\tMERGED\tDIRTY\tREMOTE\tPR\tLAST_CHAT\tBUCKET\tWORKTREE\n"

git worktree list --porcelain | awk '/^worktree /{sub(/^worktree /, ""); print}' | while IFS= read -r wt; do
	[ "$wt" = "$main_wt" ] && continue

	size=$(du -sh "$wt" 2>/dev/null | awk '{print $1}')
	head=$(git -C "$wt" rev-parse HEAD 2>/dev/null | tr 'A-F' 'a-f')
	head_ts=$(git -C "$wt" log -1 --format='%ct' HEAD 2>/dev/null || echo 0)
	age=$([ "$head_ts" -gt 0 ] 2>/dev/null && echo "$(( (now - head_ts) / 86400 ))d" || echo "?")

	# Squash-merged branches are not ancestors of the base, so PR state is the
	# real signal; merge-base only catches fast-forward/rebase merges.
	if [ -z "$head" ]; then
		merged="?"
	elif git merge-base --is-ancestor "$head" "$base" 2>/dev/null; then
		merged=YES
	else
		merged=no
	fi

	# Distinguish tracked WIP, untracked scratch, and git status failures.
	# Force --untracked-files=normal so untracked files stay visible even when
	# global or repo status.showUntrackedFiles is set to no or all.
	if porcelain=$(git -C "$wt" status --porcelain --untracked-files=normal 2>/dev/null); then
		if [ -z "$porcelain" ]; then dirty=clean
		elif printf '%s\n' "$porcelain" | grep -qv '^??'; then
			dirty="wip:$(printf '%s\n' "$porcelain" | grep -cv '^??')"
		else dirty="scratch:$(printf '%s\n' "$porcelain" | grep -c '^??')"; fi
	else
		dirty=unknown
	fi

	branch=$(git -C "$wt" symbolic-ref --quiet --short HEAD 2>/dev/null || echo "")
	if [ -z "$head" ]; then
		remote=unknown
	elif [ -z "$branch" ]; then
		remote=detached
	elif git -C "$wt" show-ref --verify --quiet "refs/remotes/origin/$branch"; then
		ahead=$(git -C "$wt" rev-list --count "origin/$branch..HEAD" 2>/dev/null || echo "")
		behind=$(git -C "$wt" rev-list --count "HEAD..origin/$branch" 2>/dev/null || echo "")
		case "$ahead:$behind" in
		0:0) remote=pushed ;;
		*[!0-9:]*|:*|*:) remote=unknown ;;
		*:0) remote="ahead${ahead}" ;;
		0:*) remote="behind${behind}" ;;
		*) remote="ahead${ahead}/behind${behind}" ;;
		esac
	else
		remote=no-remote
	fi

	pr="-"
	pr_oid=""
	pr_head_merged=no
	if [ "$pr_lookup" != ok ]; then
		pr="?"
	elif [ -n "$branch" ]; then
		# Prioritize open/draft first (highest PR number), then newest closed/merged
		# PR by number so a newer closed PR overrides an older merged PR.
		if pr_row=$(jq -r --arg b "$branch" '
			[.[] | select(.head == $b)] |
			sort_by(
				(if .state == "open" or .state == "draft" then 0 else 1 end),
				-.number
			) |
			if length > 0 then "#\(.[0].number)/\(.[0].state)\t\(.[0].headOid)" else "-\t" end
		' "$prs" 2>/dev/null) && [ -n "$pr_row" ]; then
			IFS=$'\t' read -r pr pr_oid <<< "$pr_row"
			if [ "${pr#*/}" = merged ]; then
				if [ -n "$head" ] && [ -n "$pr_oid" ] && [ "$head" = "$pr_oid" ]; then
					pr_head_merged=yes
				else
					pr="${pr}(stale)"
				fi
			fi
		else
			pr_lookup=unavailable
			pr="?"
			echo "warn: jq failed while looking up PR state for $branch; PR lookup unavailable (merged-by-git worktrees will be marked review)" >&2
		fi
	fi

	# Most recent session whose transcript operated in this worktree. Match path
	# followed by a separator or a quote so glint-482 does not match glint-482-r37.
	# On Windows, also match JSON-escaped backslash paths (C:\\...) and native paths.
	last="-"; last_ts=0
	if [ "$has_transcripts" = yes ] && [ -n "$search_tool" ]; then
		patterns=(-e "${wt}/" -e "${wt}\"")
		wt_win=""
		if command -v cygpath >/dev/null 2>&1; then
			wt_win=$(cygpath -w "$wt" 2>/dev/null || true)
		else
			case "$wt" in
			[A-Za-z]:/*) wt_win=$(printf '%s' "$wt" | sed 's|/|\\|g') ;;
			esac
		fi
		if [ -n "$wt_win" ]; then
			wt_win_esc=${wt_win//\\/\\\\}
			patterns+=(-e "${wt_win_esc}\\\\" -e "${wt_win_esc}\"")
			wt_fwd=${wt_win//\\//}
			if [ "$wt_fwd" != "$wt" ]; then
				patterns+=(-e "${wt_fwd}/" -e "${wt_fwd}\"")
			fi
		fi
		if command -v cygpath >/dev/null 2>&1; then
			wt_unix=$(cygpath -u "$wt" 2>/dev/null || true)
			if [ -n "$wt_unix" ] && [ "$wt_unix" != "$wt" ]; then
				patterns+=(-e "${wt_unix}/" -e "${wt_unix}\"")
			fi
		fi
		if [ "$search_tool" = rg ]; then
			matches=$(rg -l -F "${patterns[@]}" "$transcripts" 2>/dev/null || true)
		else
			matches=$(grep -rlF "${patterns[@]}" "$transcripts" 2>/dev/null || true)
		fi
		f=$(printf '%s\n' "$matches" \
			| sed '/^$/d' \
			| while IFS= read -r tf; do stat -c '%Y %n' "$tf" 2>/dev/null || stat -f '%m %N' "$tf"; done \
			| sort -rn | head -1)
		if [ -n "$f" ]; then last_ts=$(echo "$f" | awk '{print $1}')
			last=$(date -r "$last_ts" '+%Y-%m-%d' 2>/dev/null || date -d "@$last_ts" '+%Y-%m-%d'); fi
	fi
	recent=$([ "$last_ts" -gt 0 ] 2>/dev/null && [ $(( (now - last_ts) / 86400 )) -le 4 ] && echo yes || echo no)

	case "$dirty" in wip:*) bucket=hold-wip ;; *)
		case "$pr" in */open|*/draft) bucket=hold-open-pr ;; *)
			if [ "$dirty" != clean ]; then bucket=review
			elif [ "$recent" = yes ]; then bucket=verify-recent-chat
			elif [ "$pr_head_merged" = yes ]; then bucket=safe
			elif [ "$merged" = YES ] && [ "$pr_lookup" = ok ] && [ "$pr" != "?" ] && [ -n "$head" ]; then bucket=safe
			else bucket=review; fi ;;
		esac ;;
	esac

	printf "%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n" \
		"$size" "$age" "$merged" "$dirty" "$remote" "$pr" "$last" "$bucket" "$wt"
done | sort -t$'\t' -k1,1 -rh
