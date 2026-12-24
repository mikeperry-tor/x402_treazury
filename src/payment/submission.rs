//! Monotonic operation evidence; no new authorization, accounting or replay rights.
use anyhow::Result;
/// Monotonic evidence set before durable signed intent or a static paid send.
/// It is deliberately independent of response decoding and error text.
#[derive(Clone, Default)]
pub(crate) struct SubmissionProgress(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl SubmissionProgress {
    pub(crate) fn mark_possible(&self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
    pub(crate) fn possible(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }
}

/// Apply the acquisition's existing fee fact through final publication/output.
pub(crate) fn with_payment_context<T>(possible: bool, result: Result<T>) -> Result<T> {
    result.map_err(|error| {
        if possible {
            with_submission(error)
        } else {
            error
        }
    })
}

pub(crate) fn with_submission(error: anyhow::Error) -> anyhow::Error {
    let mut exchange = super::error::ExchangeError::capture(&error);
    exchange.may_have_charged = true;
    error.context(exchange)
}

/// The current wallet starts unsigned even when a previous attempt may charge.
pub(crate) struct Attempt {
    pub progress: SubmissionProgress,
    pub phase: super::error::Phase,
}
impl SubmissionProgress {
    pub(crate) fn attempt(&self) -> Attempt {
        Attempt {
            progress: self.clone(),
            phase: super::error::Phase::Unsigned,
        }
    }
}
impl Attempt {
    pub(crate) fn mark_possible(&mut self) {
        self.phase = super::error::Phase::Signed;
        self.progress.mark_possible();
    }
}
