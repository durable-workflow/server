//! A debug-build test seam for workflow polls that carry a request ID, and
//! for activity polls that carry a `poll_request_id` at [`PollPoint::Waiting`]
//! (Server #1204). A test
//! registers a stop for one request ID at one point; the next poll with that
//! ID to reach the point reports its arrival and waits there until the test
//! lets it go. Regressions use it to commit a duplicate's work inside a window
//! between a poll's steps, in a fixed order and without sleeping. Release
//! builds compile neither this module nor its call sites.
use std::{future::Future, pin::Pin, sync::{Mutex, PoisonError}, time::Duration};
use tokio::sync::oneshot;

/// Where a workflow poll with a request ID can be stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollPoint {
    /// A held single-kind poll whose probe found nothing and whose queue
    /// had not changed, before it waits for work.
    Waiting,
    /// After the poll's last probe and its decision to answer without a
    /// task, before it records that answer under the request ID.
    Terminal,
    /// A workflow or activity poll's claim, or an update-validation poll's
    /// probe, after its transaction began
    /// (holding the transition queue and a connection) and before its first
    /// statement (Server #1355).
    Claiming,
    /// A workflow poll's claim that has leased its task and built the answer,
    /// before it records that answer (Server #2160).
    #[cfg(test)]
    Claimed,
    /// A held query-task poll's readiness probe, before it borrows its
    /// connection; keyed by the poll's worker ID (Server #1355).
    QueryReadiness,
    /// An activity readiness probe has seen no receipt and is about to check
    /// the queue for work, with its read snapshot still open.
    #[cfg(test)]
    ActivityReceiptRead,
    /// A held workflow poll has reached its later read-slot acquisition.
    #[cfg(test)]
    WorkflowReadSlot,
}

/// A registered stop. `reached` resolves when the poll arrives; sending on
/// `release`, or dropping it, lets the poll go on.
///
/// A poll can answer without arriving, for example when the machine stalls
/// past its deadline. `reached` then fails after [`ARRIVAL_LIMIT`], so the test
/// fails instead of waiting forever.
pub struct PollPause {
    pub reached: Pin<Box<dyn Future<Output = Result<(), &'static str>> + Send>>,
    pub release: oneshot::Sender<()>,
}

/// How long a test waits for a poll to arrive at its stop.
const ARRIVAL_LIMIT: Duration = Duration::from_secs(60);

struct Stop {
    request_id: String,
    point: PollPoint,
    arrived: oneshot::Sender<()>,
    resume: oneshot::Receiver<()>,
}

static STOPS: Mutex<Vec<Stop>> = Mutex::new(Vec::new());

/// Stop the next workflow poll with `request_id` at `point`, once. The stops
/// are process-wide, so each test uses request IDs of its own.
pub fn pause_workflow_poll(request_id: &str, point: PollPoint) -> PollPause {
    let (arrived, reached) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    STOPS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Stop { request_id: request_id.to_owned(), point, arrived, resume });
    let reached = Box::pin(async move {
        match tokio::time::timeout(ARRIVAL_LIMIT, reached).await {
            Ok(Ok(())) => Ok(()),
            _ => Err("the poll answered without arriving at its stop"),
        }
    });
    PollPause { reached, release }
}

/// A poll at `point`: wait there if a test registered a stop for its ID.
pub(super) async fn stop_at(request_id: &str, point: PollPoint) {
    let stop = {
        let mut stops = STOPS.lock().unwrap_or_else(PoisonError::into_inner);
        stops
            .iter()
            .position(|stop| stop.request_id == request_id && stop.point == point)
            .map(|index| stops.swap_remove(index))
    };
    if let Some(stop) = stop {
        let _ = stop.arrived.send(());
        let _ = stop.resume.await;
    }
}
