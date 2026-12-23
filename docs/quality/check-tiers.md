# Check tiers

Decides which tests run on pull requests, on every push to `main`, nightly, and before a release.

## Background

The randomized, crash, and stress tests took most of the time of the check that every pull request and every push waits for. Pull requests are reviewed statically in full, so a merge does not need to wait for tests that sample random cases.

## Decisions

- Every pull request runs the deterministic check, and merges only when it passes.
- A pull request runs it on macOS and Windows only when a file it changes can behave differently there, such as the storage engine or a test that opens real files or starts processes, and every push to `main` runs all three systems and keeps an issue open while one fails.
- The tests of every binary run side by side, each in a process of its own, since binaries run one after another left processors idle.
- On Linux the builds under another condition, such as loom and crash points, run beside the ordinary build as a second job, while macOS runs both in one job, since its runners are scarce.
- A deterministic test stays in the pull request check however long it takes.
- A test that samples random cases, kills or crashes a process, races threads, asserts on elapsed time, or measures heap growth is left out of the pull request check and runs on every push to `main`.
- Randomized runs on every push to `main` use Linux and Windows, and a nightly run of the same tests adds macOS, since the account has only five macOS runners for every repository and its pull request checks.
- Randomized runs on `main` go one at a time per trigger, and a newer push replaces a push run still waiting, so the next run tests the latest `main`.
- Fuzz targets build once and then run side by side, one per CPU, for the same time each as when they ran one after another.
- A nightly run repeats the storage and integration tests at many times the cases, beside soak, fuzz, loom, advisory, and every-engine benchmark jobs.
- The nightly macOS tests run one job at a time, so the nightly holds one macOS runner at a time.
- The scheduled runs are set so that they start in quiet hours whether GitHub starts them on time or as late as it has, since their macOS jobs hold a runner for hours.
- Benchmark engines whose C++ builds take too long for every pull request run only nightly.
- Every task that checks the code runs from some workflow, and only tasks that measure the engine or rewrite repository files run on demand.
- Randomized and nightly runs on `main` keep one issue per failing test, with the seed it ran, and reopen that issue when the test fails again.
- A run that passes a test in every job that last failed it closes the test's issue.
- A failure from a commit older than the one its test last passed at only comments on the closed issue, since runs on `main` can finish out of order.
- A failure found on `main` is fixed in a new pull request.
- On Windows the crate's unit tests use mimalloc, since the system heap slows many threads copying large buffers to a crawl, while the library leaves the allocator to its host.
- On Windows test jobs keep temporary files on the runner's temporary drive, since syncs on the system drive are far slower.
- A check, nightly, random, or file system run that GitHub cancelled for want of a free runner alone is started again, up to six attempts.
- The multi-process refusal tests also run through network and FUSE mounts over the loopback, nightly and on pull requests that change the code they test.
- macOS has no FUSE job, since macFUSE needs a kernel or file system extension that a hosted runner cannot approve.

## Open

None
