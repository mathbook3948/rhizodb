# Branch cleanup

Decides when the repository deletes a `claude/*` branch by itself.

## Background

Merged pull requests already delete their branch, but branches of closed pull requests and branches pushed without one stayed forever. The sessions that push them cannot delete branches.

## Decisions

- A pull request closed without merging deletes its branch at once, unless an open pull request uses that branch as its head or base.
- A daily run deletes an idle `claude/*` branch that no open pull request uses, when its commits are in `main` or it still points at the last commit of a closed pull request.
- An idle branch whose commits are not in `main` and that never had a pull request is kept.
- Every deletion records the branch name and its last commit, so the branch can be restored.
- Work from a closed pull request continues on a new branch, since its old branch is gone.

## Open

None
