//! MySQL group commit (Server #1683, `docs/design/mysql-group-commit.md`).
//!
//! With `DW_MYSQL_GROUP_COMMIT` on, every writer enters one FIFO queue
//! ([`super::writer_queue`]). A joinable turn that reaches the head takes the
//! joinable turns already waiting directly behind it, up to [`MAX_MEMBERS`],
//! and runs them in one transaction under one writer-lock statement: each in
//! its own savepoint, all behind one `COMMIT`. Nothing waits for more members.
//!
//! - A member's refusal rolls back only its savepoint.
//! - A member that needs a transition of its own is retried alone, directly
//!   behind the group.
//! - A lost group (a database fault, a savepoint that cannot be rolled back)
//!   is rolled back whole before `COMMIT`, and every member without its own
//!   answer is retried alone, once, in queue order.
//! - Wakes, history sequences and replies wait for the group's `COMMIT`.
//!
//! A lone turn runs the ordinary, unchanged transition on the turn it won.
use super::store::TransitionPermit;
use super::transaction::{MemberEffects, Transaction};
use super::writer_queue::{Admission, Anchor, Queue, Ticket};
use super::{Result, RuntimeError, refuse};
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::{Semaphore, oneshot};
use tokio::time::Instant;

/// The most turns one commit carries.
pub(super) const MAX_MEMBERS: usize = 4;
/// A member that reached a transition of its own. Never answered: the
/// member is retried alone.
const BOUNDARY: &str = "group_commit_boundary";

/// `DW_MYSQL_GROUP_COMMIT`: on only when `1` or `true`. Read once.
pub(super) fn requested() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::settings::flag("DW_MYSQL_GROUP_COMMIT", false))
}

pub(super) fn boundary() -> RuntimeError {
    refuse(StatusCode::SERVICE_UNAVAILABLE, BOUNDARY)
}

fn is_boundary(error: &RuntimeError) -> bool {
    matches!(error, RuntimeError::Refused { reason: BOUNDARY, .. })
}

fn unavailable() -> RuntimeError {
    refuse(StatusCode::SERVICE_UNAVAILABLE, "storage_unavailable")
}

/// The process's writer FIFO and its per-namespace counts.
#[derive(Default)]
pub(super) struct GroupCommit {
    pub(super) queue: Arc<Queue<Queued>>,
    counts: Mutex<BTreeMap<Arc<str>, Counts>>,
}

/// A turn's boxed future (see `run_alone`).
pub(super) type BoxedTurn<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>>;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Counts {
    /// Commits by how many joinable turns each carried. A turn that ran
    /// alone counts as a commit of one.
    pub(super) commits_by_members: [u64; MAX_MEMBERS],
    pub(super) members_retried_alone: u64,
    pub(super) groups_rolled_back: u64,
}

impl GroupCommit {
    /// An exclusive writer's turn: a barrier no member is pulled past.
    pub(super) async fn exclusive(&self, deadline: Instant) -> Result<Ticket<Queued>> {
        match self.queue.enqueue(None, deadline).enter(1, |_, _| false).await {
            Some(Admission::Owner { ticket, .. }) => Ok(ticket),
            Some(Admission::Joined) => unreachable!("an exclusive writer never joins a group"),
            None => Err(RuntimeError::TransitionQueueTimeout),
        }
    }

    pub(super) fn counts(&self, namespace: &str) -> Counts {
        self.counts.lock().expect("group commit counts").get(namespace).copied().unwrap_or_default()
    }

    fn count(&self, namespace: &Arc<str>, change: impl FnOnce(&mut Counts)) {
        change(self.counts.lock().expect("group commit counts").entry(namespace.clone()).or_default());
    }

    /// The operator metric (`group_commit`).
    pub(super) fn metric(&self, namespace: &str) -> Value {
        let counts = self.counts(namespace);
        json!({
            "enabled": true,
            "max_members": MAX_MEMBERS,
            "commits_by_members_1_to_4": counts.commits_by_members,
            "members_retried_alone": counts.members_retried_alone,
            "groups_rolled_back": counts.groups_rolled_back,
        })
    }
}

/// The poll settings a turn answers with, owned so the turn can wait.
#[derive(Clone)]
pub(super) struct Polling {
    protocol: Option<String>,
    pages: super::history_pages::HistoryPages,
    default_wait: u64,
}

impl Polling {
    pub(super) fn of(config: super::carried_polls::Config<'_>) -> Self {
        Self { protocol: config.protocol.map(str::to_owned), pages: config.pages, default_wait: config.default_wait }
    }

    pub(super) fn config(&self) -> super::carried_polls::Config<'_> {
        super::carried_polls::Config { protocol: self.protocol.as_deref(), pages: self.pages, default_wait: self.default_wait }
    }
}

/// A joinable turn, after every step that runs before the writer lock.
/// Its inputs are kept whole, so a member can be retried alone.
#[derive(Clone)]
pub(super) enum Turn {
    /// A v2 activity continuation without external payloads.
    V2(super::continuation_v2::V2Turn),
    /// A workflow-task completion (with any local-activity markers and
    /// carried polls), not a checkpoint, without external payloads or a
    /// resolved signal.
    WorkflowTask(WorkflowTaskTurn),
    /// An activity completion without a v1 prefix or an external result.
    Activity(ActivityTurn),
}

#[derive(Clone)]
pub(super) struct WorkflowTaskTurn {
    pub(super) task_id: String,
    pub(super) body: Value,
    pub(super) transition_codec: Arc<Semaphore>,
    pub(super) worker: Option<super::runtime_credentials::Principal>,
    pub(super) limits: super::memo_limits::StructuralLimits,
    pub(super) carriers: super::carried_polls::Carriers,
}

#[derive(Clone)]
pub(super) struct ActivityTurn {
    pub(super) task_id: String,
    pub(super) body: Value,
    pub(super) result: String,
    pub(super) workflow_poll: Option<super::carried_polls::WorkflowPoll>,
}

impl Turn {
    #[cfg(test)]
    pub(super) fn task_id(&self) -> &str {
        match self {
            Self::V2(turn) => turn.task_id(),
            Self::WorkflowTask(turn) => &turn.task_id,
            Self::Activity(turn) => &turn.task_id,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::V2(_) => "activity_continuation_v2",
            Self::WorkflowTask(_) => "workflow_task_completion",
            Self::Activity(_) => "activity_completion",
        }
    }
}

pub(super) struct Queued {
    namespace: Arc<str>,
    turn: Turn,
    arrived: chrono::DateTime<chrono::Utc>,
    polling: Polling,
    reply: oneshot::Sender<Result<Value>>,
}

/// A member's answer, built before `COMMIT` and delivered after it.
pub(super) enum Staged {
    V2(super::continuation_v2::StagedAnswer),
    WorkflowTask(Value),
    Activity(Value),
}

struct Member {
    queued: Queued,
    outcome: Result<Staged>,
    effects: Arc<MemberEffects>,
    /// No earlier member had released writes when this one ran, so its
    /// view held only committed state.
    independent: bool,
}

impl Member {
    /// The answer holds whatever becomes of the group: the member wrote
    /// nothing and read nothing an earlier member wrote.
    fn stands_alone(&self) -> bool {
        self.independent && !self.effects.released()
    }
}

store_methods! {
    /// Queue a joinable turn and answer it once its commit, or its group's,
    /// is durable.
    ///
    /// Boxed where it is built (see `run_alone`).
    pub(super) fn submit_grouped(&self, turn: Turn, polling: Polling) -> BoxedTurn<'_, Value> {
        Box::pin(async move {
            let group = self.grouped_transitions.clone().expect("group commit is on");
            let (reply, answered) = oneshot::channel();
            let queued = Queued { namespace: self.namespace.clone(), turn, arrived: super::worker_silence::arrived(), polling, reply };
            let admitted = group.queue.enqueue(Some(queued), self.transition_deadline(None))
                .enter(MAX_MEMBERS, |first, next| first.namespace == next.namespace && !next.reply.is_closed())
                .await.ok_or(RuntimeError::TransitionQueueTimeout)?;
            if let Admission::Owner { ticket, mut work } = admitted {
                #[cfg(test)]
                self.test_transitions.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if work.len() == 1 {
                    self.lone(ticket, work.pop().expect("admitted turn")).await?;
                } else {
                    // The group outlives the request that leads it: the other
                    // members' answers do not depend on its client.
                    let store = self.in_namespace(&self.namespace);
                    tokio::spawn(async move { store.lead(ticket, work).await });
                }
            }
            answered.await.unwrap_or_else(|_| Err(unavailable()))
        })
    }

    /// One turn on the turn it won: the ordinary transition, unchanged.
    fn lone(&self, ticket: Ticket<Queued>, queued: Queued) -> BoxedTurn<'_, ()> {
        Box::pin(async move {
            let Queued { namespace, turn, arrived, polling, reply } = queued;
            let slot = Arc::new(Mutex::new(Some(TransitionPermit::Grouping { _ticket: Box::new(ticket) })));
            let mut store = self.in_namespace(&namespace);
            store.reserved_permit = Some(slot.clone());
            let result = super::worker_silence::for_arrival(arrived, store.run_alone(turn, &polling)).await;
            // A turn refused before it began never used its place; release it
            // even if a clone of the store outlives this call.
            drop(slot.lock().expect("reserved permit").take());
            if result.is_ok() && let Some(group) = &self.grouped_transitions {
                group.count(&namespace, |counts| counts.commits_by_members[0] += 1);
            }
            let _ = reply.send(result);
            Ok(())
        })
    }

    /// The ordinary transition for a turn: its own `begin()`, commit and
    /// delivery, exactly as with the switch off.
    ///
    /// Each kind's future is built and boxed here, not in the caller's poll
    /// frame, so a grouped path costs no more stack than the ordinary one
    /// (debug test threads have 2 MiB stacks).
    fn run_alone<'a>(&'a self, turn: Turn, polling: &'a Polling) -> BoxedTurn<'a, Value> {
        match turn {
            Turn::V2(turn) => Box::pin(self.run_v2_alone(turn, polling.config())),
            Turn::WorkflowTask(turn) => Box::pin(async move {
                self.complete_or_checkpoint_in(&turn.task_id, turn.body, turn.transition_codec, Default::default(),
                    turn.worker, polling.config(), turn.limits, None, None, None, false, Some(turn.carriers))
                    .await.map(|(_, answer)| answer)
            }),
            Turn::Activity(turn) => Box::pin(async move {
                let mut tx = self.begin().await?;
                let mut response = self.complete_activity_in(&mut tx, &turn.task_id, turn.body, None, turn.result,
                    turn.workflow_poll, None, None).await?;
                tx.commit().await?;
                super::carried_polls::refresh_workflow_clock(&mut response);
                self.wake.notify_waiters();
                Ok(response)
            }),
        }
    }

    /// Stage one member on its savepoint. The transaction to release comes
    /// back with the answer; `None` keeps nothing (a replay).
    /// Boxed per kind, as [`run_alone`](Self::run_alone) is.
    fn stage_member<'a, 'tx: 'a>(
        &'a self, tx: Transaction<'tx, DB>, turn: Turn, polling: &'a Polling,
    ) -> BoxedTurn<'a, (Option<Transaction<'tx, DB>>, Staged)> {
        match turn {
            Turn::V2(turn) => Box::pin(async move {
                let (tx, staged) = self.stage_v2_member(tx, turn, polling.config()).await?;
                let keep = matches!(staged, super::continuation_v2::StagedAnswer::Recorded(_));
                Ok((keep.then_some(tx), Staged::V2(staged)))
            }),
            Turn::WorkflowTask(turn) => Box::pin(async move {
                let (tx, answer) = self.complete_or_checkpoint_in(&turn.task_id, turn.body, turn.transition_codec,
                    Default::default(), turn.worker, polling.config(), turn.limits, None, Some(tx), None, true,
                    Some(turn.carriers)).await?;
                Ok((tx, Staged::WorkflowTask(answer)))
            }),
            Turn::Activity(turn) => Box::pin(async move {
                let mut tx = tx;
                let response = self.complete_activity_in(&mut tx, &turn.task_id, turn.body, None, turn.result,
                    turn.workflow_poll, None, None).await?;
                Ok((Some(tx), Staged::Activity(response)))
            }),
        }
    }

    async fn deliver(&self, staged: Staged, polling: &Polling) -> Result<Value> {
        match staged {
            Staged::V2(staged) => self.deliver_v2_turn(staged, polling.config()).await,
            Staged::WorkflowTask(answer) => Ok(answer),
            Staged::Activity(mut response) => {
                super::carried_polls::refresh_workflow_clock(&mut response);
                Ok(response)
            }
        }
    }

    /// A store for staging members. Its transitions are refused, its wakes
    /// reach no one (the leader wakes after `COMMIT`), and in debug builds
    /// it cannot read outside the member's transaction.
    pub(super) fn group_member_store(&self) -> Self {
        let mut member = self.in_namespace(&self.namespace);
        member.group_member = true;
        member.grouped_transitions = None;
        member.reserved_permit = None;
        member.wake = Arc::new(tokio::sync::Notify::new());
        #[cfg(debug_assertions)]
        {
            member.pool = self.group_audit_pool();
            member.maintenance_pool = None;
        }
        member
    }

    /// Debug builds: a pool that panics on its first connection, so a member
    /// that reads through the pool fails every test that groups it.
    #[cfg(debug_assertions)]
    fn group_audit_pool(&self) -> sqlx::Pool<DB> {
        self.group_audit_pool.get_or_init(|| {
            let options = (*self.pool.connect_options()).clone();
            sqlx::pool::PoolOptions::<DB>::new()
                .max_connections(1)
                .min_connections(0)
                .after_connect(|_, _| Box::pin(async {
                    panic!("a group-commit member read outside its transaction (Server #1683)");
                }))
                .connect_lazy_with(options)
        }).clone()
    }

    /// Run a group of at least two members and answer each.
    async fn lead(&self, ticket: Ticket<Queued>, work: Vec<Queued>) {
        let group = self.grouped_transitions.clone().expect("group commit is on");
        let deadline = self.transition_deadline(None);
        let mut anchor = ticket.anchor();
        let reserve = |anchor: &mut Anchor| {
            let ticket = group.queue.enqueue_behind(anchor, deadline);
            *anchor = ticket.anchor();
            ticket
        };
        let mut transaction = match self.begin_with_permit(TransitionPermit::Grouping { _ticket: Box::new(ticket) }).await {
            Ok(transaction) => transaction,
            Err(_) => {
                for queued in work {
                    let _ = queued.reply.send(Err(unavailable()));
                }
                return;
            }
        };
        let member_store = self.group_member_store();
        let mut members: Vec<Member> = Vec::new();
        let mut retries: Vec<(Ticket<Queued>, Queued)> = Vec::new();
        let mut lost: Vec<Queued> = Vec::new();
        let mut waiting = work.into_iter();
        while let Some(queued) = waiting.next() {
            if queued.reply.is_closed() {
                continue;
            }
            let effects = Arc::new(MemberEffects::default());
            let independent = !members.iter().any(|member| member.effects.released());
            #[cfg(test)]
            let fault = self.test_group_fault.lock().expect("group fault").take_if(|fault| fault.task_id() == queued.turn.task_id());
            let outcome = async {
                let member = transaction.begin_group_member(effects.clone()).await?;
                // A fixture's turn that reaches a transition of its own.
                #[cfg(test)]
                if matches!(fault, Some(super::group_commit_tests::GroupFault::Boundary(_))) {
                    drop(member_store.begin().await?);
                }
                let (member, staged) = super::worker_silence::for_arrival(queued.arrived, member_store.stage_member(member, queued.turn.clone(), &queued.polling)).await?;
                if let Some(member) = member {
                    member.commit().await?;
                }
                // A database fault after the member's work was released.
                #[cfg(test)]
                if matches!(fault, Some(super::group_commit_tests::GroupFault::Database(_))) {
                    return Err(RuntimeError::Database(sqlx::Error::Protocol("injected group commit fault".into())));
                }
                Ok(staged)
            }.await;
            let error = match outcome {
                Ok(staged) => {
                    members.push(Member { queued, outcome: Ok(staged), effects, independent });
                    continue;
                }
                Err(error) => error,
            };
            // A database fault may have ended the whole transaction, and a
            // member that released work before reaching a transition of its
            // own cannot be undone alone. Otherwise its savepoint rollback
            // must have left the group usable.
            let boundary = is_boundary(&error);
            let usable = !error.is_storage_unavailable() && !(boundary && effects.released())
                && transaction.probe().await.is_ok();
            if !usable {
                lost.push(queued);
                lost.extend(waiting.by_ref());
                break;
            }
            if boundary {
                eprintln!("{}", json!({"event": "group_commit_member_retried_alone", "kind": queued.turn.kind(),
                    "namespace": queued.namespace.as_ref()}));
                retries.push((reserve(&mut anchor), queued));
            } else {
                members.push(Member { queued, outcome: Err(error), effects, independent });
            }
        }
        let committed = if lost.is_empty() {
            #[cfg(test)]
            {
                let gate = self.test_group_commit_gate.lock().expect("group commit test gate").take();
                if let Some(gate) = gate {
                    gate.controls.entered.notify_one();
                    gate.controls.resume.notified().await;
                    if gate.abort {
                        drop(transaction);
                        return self.finish(members, false, retries).await;
                    }
                }
            }
            transaction.commit().await.is_ok()
        } else {
            // `COMMIT` never ran, so nothing here is durable. Every member
            // whose answer depended on the group is retried alone, behind
            // the group, before the rollback gives up its place.
            let mut kept = Vec::new();
            let mut again = Vec::new();
            for member in members {
                if member.stands_alone() {
                    kept.push(member);
                } else {
                    again.push(member.queued);
                }
            }
            for queued in again.into_iter().chain(lost).filter(|queued| !queued.reply.is_closed()) {
                retries.push((reserve(&mut anchor), queued));
            }
            let _ = transaction.rollback().await;
            group.count(&self.namespace, |counts| counts.groups_rolled_back += 1);
            members = kept;
            false
        };
        self.finish(members, committed, retries).await;
    }

    /// Publish a committed group's wakes, then answer its members and run
    /// its retries alone, in queue order.
    async fn finish(&self, members: Vec<Member>, committed: bool, retries: Vec<(Ticket<Queued>, Queued)>) {
        let group = self.grouped_transitions.clone().expect("group commit is on");
        if committed {
            let mut woken = BTreeSet::new();
            let mut sequences = BTreeMap::new();
            let mut summaries = BTreeSet::new();
            for member in &members {
                member.effects.merge_into(&mut woken, &mut sequences);
                member.effects.merge_summaries_into(&mut summaries);
            }
            // Deferred run summaries (`DW_ASYNC_RUN_SUMMARY`) are projected
            // only once the group's COMMIT made their outbox rows durable.
            if !summaries.is_empty() {
                self.run_summaries.enqueue(summaries);
            }
            if !woken.is_empty() {
                self.history_wakes.committed(&woken, &sequences);
            }
            self.wake.notify_waiters();
            let carried = members.iter().filter(|member| member.effects.released()).count();
            if carried > 0 {
                group.count(&self.namespace, |counts| counts.commits_by_members[carried.min(MAX_MEMBERS) - 1] += 1);
            }
        }
        // A replay can wait for a carried poll after COMMIT; the retries
        // behind this group must not wait for it.
        let store = self.in_namespace(&self.namespace);
        tokio::spawn(async move {
            futures_util::future::join_all(members.into_iter().map(|member| {
                let store = &store;
                async move {
                    let stands = member.stands_alone();
                    let Member { queued, outcome, .. } = member;
                    let result = match outcome {
                        _ if !committed && !stands => Err(unavailable()),
                        Ok(staged) => store.deliver(staged, &queued.polling).await,
                        Err(error) => Err(error),
                    };
                    let _ = queued.reply.send(result);
                }
            })).await;
        });
        for (ticket, queued) in retries {
            group.count(&self.namespace, |counts| counts.members_retried_alone += 1);
            match ticket.enter(1, |_, _| false).await {
                Some(Admission::Owner { ticket, .. }) => {
                    let _ = self.lone(ticket, queued).await;
                }
                _ => {
                    let _ = queued.reply.send(Err(RuntimeError::TransitionQueueTimeout));
                }
            }
        }
    }
}
