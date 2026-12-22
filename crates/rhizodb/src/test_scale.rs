/// The environment variable that multiplies the cases of the randomized tests, for nightly runs.
pub(crate) const SCALE_ENV: &str = "RHIZODB_TEST_SCALE";

/// `fast` cases, the count CI runs, times the scale the environment sets.
pub(crate) fn cases(fast: u32) -> u32 {
    let scale = std::env::var(SCALE_ENV)
        .ok()
        .and_then(|scale| scale.parse::<u32>().ok())
        .unwrap_or(1);
    fast.saturating_mul(scale.max(1))
}

/// The seed a sampled test runs with: `RHIZODB_TEST_SEED` when set, so a failure replays, and
/// otherwise one drawn from the clock. It is written to stderr, past the test harness's capture.
pub(crate) fn seed() -> u64 {
    let seed = std::env::var("RHIZODB_TEST_SEED")
        .ok()
        .and_then(|seed| seed.parse().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_nanos() as u64)
        });
    let thread = std::thread::current();
    eprintln!(
        "{} runs with RHIZODB_TEST_SEED={seed}",
        thread.name().unwrap_or("a test")
    );
    seed
}

/// A SplitMix64 stream, which a test seeds through its field.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }

    pub(crate) fn chance(&mut self, numerator: u64, denominator: u64) -> bool {
        self.below(denominator) < numerator
    }

    pub(crate) fn pick<'a, V>(&mut self, items: &'a [V]) -> &'a V {
        &items[self.below(items.len() as u64) as usize]
    }
}

/// About `budget` points of `from..total`: evenly spaced ones offset by the seed, and a quarter
/// as many that the seed scatters.
pub(crate) fn points(from: u64, total: u64, budget: u64, seed: u64) -> Vec<u64> {
    let span = total - from;
    let stride = (span / budget.max(1)).max(1);
    let mut points: Vec<u64> = (from + seed % stride..total)
        .step_by(stride as usize)
        .collect();
    let mut state = total ^ seed;
    for _ in 0..budget / 4 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        points.push(from + (state >> 33) % span);
    }
    points.sort_unstable();
    points.dedup();
    points
}
