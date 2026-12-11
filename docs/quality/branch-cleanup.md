# Branch cleanup

Decides when the repository deletes a `claude/*` branch by itself.

## Background

Merged pull requests already delete their branch, but branches of closed pull requests and branches pushed without one stayed forever. The sessions that push them cannot delete branches.

## Decisions

- A pull request closed without merging deletes its branch at once, unless an open pull request uses that branch as its head or base.
- A daily or manual run deletes a `claude/*` branch that no open pull request uses as head or base and that nobody pushed to for three days, when its commits are in `main` or it still points at the last commit of a closed pull request.
- That run keeps an idle branch whose commits are not in `main` and that never had a pull request, and lists it in the run summary.
- A manual run asked to delete unmerged branches deletes those too.
- Every deletion writes the branch name and its last commit to the run summary, so the branch can be restored.
- Work from a closed pull request continues on a new branch, since its old branch is gone.

## Open

None
