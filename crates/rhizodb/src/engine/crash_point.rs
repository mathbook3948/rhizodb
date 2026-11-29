//! Named points of the multi-process write path where a build made with `--cfg crash_points`
//! aborts its process, so a test kills a writer at an exact step of a commit, a hand-over of the
//! log's tail, or a checkpoint. A test build instead runs a death that the test armed on its
//! own thread, and other builds compile every point to nothing.

/// Aborts the process when `RHIZODB_CRASH_POINT` names `name` and this is the hit it counts
/// to, written as `<name>:<hit>`, in a build made with `--cfg crash_points`.
#[cfg(crash_points)]
pub(crate) fn reached(name: &str) {
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    static TARGET: OnceLock<Option<(String, u64)>> = OnceLock::new();
    static HITS: AtomicU64 = AtomicU64::new(0);
    let target = TARGET.get_or_init(|| {
        let value = std::env::var("RHIZODB_CRASH_POINT").ok()?;
        let (point, hit) = value.rsplit_once(':')?;
        Some((point.to_owned(), hit.parse().ok()?))
    });
    if let Some((point, hit)) = target
        && point == name
        && HITS.fetch_add(1, Ordering::SeqCst) + 1 == *hit
    {
        std::process::abort();
    }
}

/// Does nothing outside a build made with `--cfg crash_points`.
#[cfg(not(any(crash_points, test)))]
#[inline(always)]
pub(crate) fn reached(_name: &str) {}

/// What a simulated process does when it dies at a point, in a test.
#[cfg(test)]
pub(crate) type Death = Box<dyn FnOnce()>;

#[cfg(test)]
type Dying = Option<(String, u64, Death)>;

#[cfg(test)]
thread_local! {
    static DYING: std::cell::RefCell<Dying> = const { std::cell::RefCell::new(None) };
}

/// In a test, runs on this thread the death that [`die_at`] armed, at the `hit`-th time from
/// then that this thread reaches its point, so a simulated process dies at that exact step.
#[cfg(all(test, not(crash_points)))]
pub(crate) fn reached(name: &str) {
    let death = DYING.with(|dying| {
        let mut dying = dying.borrow_mut();
        match dying.as_mut() {
            Some((point, hit, _)) if point == name => {
                *hit -= 1;
                if *hit == 0 {
                    return dying.take().map(|(_, _, death)| death);
                }
                None
            }
            _ => None,
        }
    });
    if let Some(death) = death {
        death();
    }
}

/// Runs `death` on this thread at the `hit`-th next time it reaches `point`, or disarms it with
/// `None`. A build made with `--cfg crash_points` aborts at its own points instead.
#[cfg(test)]
pub(crate) fn die_at(point: Option<(&str, u64, Death)>) {
    DYING.with(|dying| {
        *dying.borrow_mut() =
            point.map(|(point, hit, death)| (point.to_owned(), hit.max(1), death));
    });
}
/// Shrinks the log's segments, the memtable, and the checkpoint stages when
/// `RHIZODB_CRASH_TUNING` is set, in a build made with `--cfg crash_points`, so a short test
/// reaches every point of a rollover and a staged checkpoint.
#[cfg(crash_points)]
pub(crate) fn tuned(options: super::store::EngineOptions) -> super::store::EngineOptions {
    if std::env::var_os("RHIZODB_CRASH_TUNING").is_none() {
        return options;
    }
    super::store::EngineOptions {
        segment_target: 64 << 10,
        memtable_limit: 256 << 10,
        wal_limit: 1 << 20,
        stage_floor: 8,
        ..options
    }
}

/// Leaves `options` as they are outside a build made with `--cfg crash_points`.
#[cfg(not(crash_points))]
#[inline(always)]
pub(crate) fn tuned(options: super::store::EngineOptions) -> super::store::EngineOptions {
    options
}
