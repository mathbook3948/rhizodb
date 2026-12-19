use std::time::Duration;
use std::time::Instant;

use crate::error::Error;
use crate::error::ErrorKind;
use crate::query::stop::Stop;
use crate::query::update::Graveyard;

use super::retried;

fn failing(kind: ErrorKind, failures: usize) -> impl FnMut(&mut Graveyard) -> Result<usize, Error> {
    let mut runs = 0;
    move |_| {
        runs += 1;
        if runs <= failures {
            Err(Error::new(kind, "a failure the test put in"))
        } else {
            Ok(runs)
        }
    }
}

#[test]
fn a_transient_failure_is_retried_until_the_work_succeeds() {
    let runs = retried(
        Duration::from_secs(5),
        &Stop::default(),
        &mut Graveyard::default(),
        failing(ErrorKind::TransactionAborted, 3),
    )
    .unwrap();
    assert_eq!(runs, 4);
}

#[test]
fn a_time_past_any_instant_retries_without_a_deadline() {
    let runs = retried(
        super::retry_time(crate::query::datum::Datum::Float(1e300)).unwrap(),
        &Stop::default(),
        &mut Graveyard::default(),
        failing(ErrorKind::WriterBusy, 2),
    )
    .unwrap();
    assert_eq!(runs, 3);
}

#[test]
fn a_storage_failure_is_not_retried() {
    let mut runs = 0;
    let error = retried(
        Duration::from_secs(5),
        &Stop::default(),
        &mut Graveyard::default(),
        |_| -> Result<(), Error> {
            runs += 1;
            Err(Error::new(ErrorKind::Storage, "a failure the test put in"))
        },
    )
    .unwrap_err();
    assert_eq!((error.kind(), runs), (ErrorKind::Storage, 1));
}

#[test]
fn another_failure_is_not_retried() {
    let mut runs = 0;
    let error = retried(
        Duration::from_secs(5),
        &Stop::default(),
        &mut Graveyard::default(),
        |_| -> Result<(), Error> {
            runs += 1;
            Err(Error::new(
                ErrorKind::DivisionByZero,
                "a failure the test put in",
            ))
        },
    )
    .unwrap_err();
    assert_eq!((error.kind(), runs), (ErrorKind::DivisionByZero, 1));
}

#[test]
fn a_zero_time_still_retries_once() {
    let mut runs = 0;
    let started = Instant::now();
    let error = retried(
        Duration::ZERO,
        &Stop::default(),
        &mut Graveyard::default(),
        |_| -> Result<(), Error> {
            runs += 1;
            Err(Error::new(
                ErrorKind::TransactionAborted,
                "a failure the test put in",
            ))
        },
    )
    .unwrap_err();
    assert_eq!((error.kind(), runs), (ErrorKind::TransactionAborted, 2));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn retries_stop_once_the_time_has_passed() {
    let mut runs = 0;
    let started = Instant::now();
    let error = retried(
        Duration::from_millis(200),
        &Stop::default(),
        &mut Graveyard::default(),
        |_| -> Result<(), Error> {
            runs += 1;
            Err(Error::new(
                ErrorKind::WriterBusy,
                "a failure the test put in",
            ))
        },
    )
    .unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(error.kind(), ErrorKind::WriterBusy);
    assert!(runs > 2, "{runs}");
    assert!(elapsed >= Duration::from_millis(200), "{elapsed:?}");
    assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
}
