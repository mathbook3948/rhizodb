# Check tiers

Decides which tests run on pull requests, on every push to `main`, nightly, and before a release.

## Background

The randomized, crash, and stress tests took most of the time of the check that every pull request and every push waits for. Pull requests are reviewed statically in full, so a merge does not need to wait for tests that sample random cases.

## Decisions

- Every pull request runs `mise run check` on Linux, macOS, and Windows, and merges only when it passes.
- `mise run check` runs the formatting, guard, license, and lint checks, every test not marked ignored, the doctests, the TCK, and the examples, and it compiles every test.
- A test is marked ignored, with the reason that `mise run random` runs it, when it draws its cases from proptest or a random seed, scales its cases with `RHIZODB_TEST_SCALE`, fails or crashes at every point of an operation, kills a process, races threads to stress them, asserts on elapsed time, or measures heap growth.
- A deterministic test stays in `mise run check` however long it takes.
- `mise run random` runs every ignored test outside the TCK crate except the engine benchmarks, at the case counts that a scale of one gives.
- The child process entry points of the kill tests are ignored too, and they do nothing without the environment variable their parent sets.
- Every pull request and push to `main` also fuzzes each fuzz target for a fixed time and compares query results with LadybugDB, beside running every benchmark workload at a tiny scale.
- Every push to `main` runs `mise run random` on Linux, macOS, and Windows.
- The nightly workflow runs the ignored storage and integration tests at a hundred times the cases, beside the soak, advisory, fuzz, loom, and every-engine benchmark jobs.
- The loom job runs the session's loom models in a release build with debug assertions and more preemptions than the check's debug run explores.
- The benchmark job runs every workload at a tiny scale with DuckDB and CozoDB too, whose C++ builds are too long for every pull request.
- Every mise task that checks the code runs from a workflow, named by `mise run` or as the command of a step, or through a task that such a task depends on or calls.
- Only the tasks that measure the engine or rewrite files in the repository run on demand, a guard keeps their list, and a check fails when a task is in neither group.
- A deep test whose cases at a hundred times would keep its nightly job past its timeout stops at a bound of its own, which a scale of one never reaches.
- Every test that scales its cases with `RHIZODB_TEST_SCALE` is selected by the nightly's deep tasks, and a check fails when one is not.
- A workflow job that sets up mise installs its tools only in that step, and its `mise run` steps never install one.
- A failed run of the random or nightly workflow on `main` opens an issue labelled `bug` for each failing test, or comments on the open issue of the same title, with the seed it ran and a link to the run.
- An issue title names the test binary with the test, and more than five failing tests in one run share one issue whose title names no count.
- A test binary that exits without naming a failed test, as a crash or abort does, gets an issue of its own, and a failed job whose log names no test binary at all opens an issue for the job.
- An issue body is cut to fit GitHub's limit, and it says how much output it left out.
- A nightly job that times out or is cancelled counts as failed, so its log is uploaded and reported as a failed job's is.
- The nightly runs the deep storage tests and the deep integration tests as two jobs, each with its own timeout, so one that runs long never cuts the other off, and each uploads only its own log.
- The nightly deep integration job on Windows gets a longer timeout than on Linux and macOS, sized to how much slower its runners run those tests, and runs the same case counts.
- On Windows the crate's unit tests use mimalloc as their allocator, since the system heap slows several test threads that each copy many large buffers to a crawl, and the library itself leaves the allocator to its host.
- On Windows every test job keeps its temporary files on the runner's temporary drive rather than the system drive, since a sync on the system drive takes about fifteen times as long.
- A Linux workflow mounts a FUSE view that forwards locks and an SMB share of local directories over the loopback and runs the multi-process refusal tests through both, nightly, on demand, and on pull requests that change the code it tests.
- The same workflow shares a local directory over SMB on Windows and runs those tests through the loopback path of the share.
- On macOS it exports a local directory over NFS, mounts it through the loopback, and runs those tests through the mount.
- macOS has no FUSE job, since macFUSE needs a kernel or file system extension that a hosted runner cannot approve.
- That workflow installs bindfs, Samba, and cifs-utils from the runner's packages, since mise provides none of them, and a failed run on `main` reports as the random workflow does.
- The runs of every ignored test leave out the foreign file system tests, which fail without the mounts that workflow sets up.
- A failure found on `main` is fixed in a new pull request.
- Nothing is published except by the release workflow, run on a `v*` tag or dispatched on `main`, and a release runs `mise run random` and `mise run loom` before it publishes.

## Open

None
