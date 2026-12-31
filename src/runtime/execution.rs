//! Runtime database selection without duplicating durable transitions.
use super::{Result, mysql::MySqlStorage, postgres::PostgresStorage, refuse, replay_history::PageRequest, sqlite, store::Store};
use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::{MySql, Postgres, Sqlite, mysql::MySqlConnectOptions, postgres::PgConnectOptions};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Semaphore, watch},
    task::JoinHandle,
};

/// How many shorter parts of a refused completion are tried for its finished
/// local activities.
const REFUSED_PARTS: usize = 8;

enum DatabaseOptions<'a> {
    Sqlite(&'a str),
    Postgres(PgConnectOptions),
    MySql(MySqlConnectOptions),
}

pub(super) enum Storage {
    Sqlite(Store<Sqlite>),
    Postgres(Store<Postgres>),
    MySql(Store<MySql>),
}

#[cfg(test)]
#[path = "query_codec_tests.rs"]
mod query_codec_tests;

#[cfg(test)]
#[path = "transition_codec_tests.rs"]
mod transition_codec_tests;

#[cfg(test)]
#[path = "continuation_atomic_tests.rs"]
pub(super) mod continuation_atomic_tests;

#[derive(Clone)]
pub struct Runtime {
    storage: Arc<Storage>,
    pub(crate) token: Arc<str>,
    pub(crate) role_tokens: [Option<Arc<str>>; 3],
    /// `DW_METRICS_TOKEN`: the scrape-only credential for `GET /metrics`
    /// (Server #534). It is not a role token, so it never changes the legacy
    /// token's access.
    pub(crate) metrics_token: Option<Arc<str>>,
    /// `DW_VIEWER_TOKEN`: the read-only `viewer` role (server#1691). Like the
    /// metrics credential it is not one of PHP's role tokens, so configuring
    /// it never changes the legacy token's access.
    pub(crate) viewer_token: Option<Arc<str>>,
    /// `DW_WATERLINE_*` (server#1691): sessions and the cookie API mount,
    /// or `None` while the UI is off.
    pub(crate) waterline: Option<Arc<super::WaterlineSettings>>,
    /// The Waterline UI served under the base path (server#1691); `None`
    /// answers its pages `503`. The binary refuses to enable Waterline
    /// without one.
    pub(crate) waterline_ui: Option<Arc<super::WaterlineUi>>,
    /// `DW_AUTH_DRIVER=none` and `DW_RUNTIME_CREDENTIALS_ENABLED`.
    pub(crate) auth: AuthOptions,
    /// Process-local failed-auth throttling, trusted proxies, negative token
    /// cache and auth-failure metrics/logging.
    pub(crate) auth_guard: Arc<super::auth_guard::AuthGuard>,
    scheduler: Arc<TimerScheduler>,
    pub(super) signal_codec: Arc<Semaphore>,
    // Codec work done while holding the transition lock takes this permit,
    // never `signal_codec`, so a transition never queues behind reads for
    // codec capacity.
    pub(super) transition_codec: Arc<Semaphore>,
    pub(super) external: Arc<super::ExternalPayloadConfig>,
    pub(super) queries: Arc<super::QueryTaskConfig>,
    /// The package's signal, update and payload ceilings (DW_V2_LIMIT_*).
    pub(super) structural: super::StructuralLimits,
    observability_context: bool,
    avro_json_activity_poll: bool,
    avro_json_signal_input: bool,
    avro_json_selected_run_signal_input: bool,
    avro_json_signal_with_start_input: bool,
    avro_json_update_input: bool,
    avro_json_message_stream_input: bool,
    avro_json_activity_worker_input: bool,
    avro_json_workflow_worker_input: bool,
    avro_json_workflow_task_responses: bool,
    workflow_response_fallbacks: super::avro_json_workflow_egress::Fallbacks,
    avro_json_strict_activity_workers: bool,
    avro_json_strict_workflow_workers: bool,
    strict_declines: super::avro_json_strict::Declines,
}

struct TimerScheduler {
    stop: watch::Sender<bool>,
    task: Mutex<Option<JoinHandle<()>>>,
    /// The maintenance loop's retention, apart from the ticker so a long
    /// prune never delays timers (Server #633).
    retention: Mutex<Option<JoinHandle<()>>>,
    /// Server #1746: the deferred service-call handler recovery.
    service_calls: Mutex<Option<JoinHandle<()>>>,
    healthy: Arc<AtomicBool>,
    /// Whether the ticker also runs the repair pass (`maintenance_repair_enabled`).
    repair: Arc<AtomicBool>,
}

/// Whether the ticker runs the repair pass, as PHP's separate `scheduler`
/// container does. A PHP server container never repairs on its own, so the
/// native binary takes that role only when asked: `DW_RUST_MAINTENANCE_LOOP=1`
/// (the native image sets it, having no separate scheduler).
/// `DW_V2_MATCHING_ROLE_QUEUE_WAKE=false` or `0` still turns it off, as it
/// turns off PHP's.
fn maintenance_repair_enabled() -> bool {
    crate::settings::flag("DW_RUST_MAINTENANCE_LOOP", false) && crate::settings::flag("DW_V2_MATCHING_ROLE_QUEUE_WAKE", true)
}

impl TimerScheduler {
    fn new() -> Self {
        let (stop, _) = watch::channel(false);
        Self {
            stop,
            task: Mutex::new(None),
            retention: Mutex::new(None),
            service_calls: Mutex::new(None),
            healthy: Arc::new(AtomicBool::new(true)),
            repair: Arc::new(AtomicBool::new(maintenance_repair_enabled())),
        }
    }
    fn start(&self, storage: Arc<Storage>) {
        // Under storage pressure no maintenance pass starts (Server #951): no
        // timer, schedule, repair, timeout or retention turn adds writes.
        let admission = match &*storage {
            Storage::Sqlite(store) => store.storage_admission.clone(),
            Storage::Postgres(store) => store.storage_admission.clone(),
            Storage::MySql(store) => store.storage_admission.clone(),
        };
        let retention_admission = admission.clone();
        // With the maintenance loop on, closed runs past their namespace's
        // retention are pruned every minute, whatever workers are connected.
        let mut retention_stop = self.stop.subscribe();
        let retention_enabled = self.repair.clone();
        let retention_storage = storage.clone();
        let retention = tokio::spawn(async move {
            let interval = Duration::from_secs(super::retention::MAINTENANCE_INTERVAL_SECONDS);
            loop {
                tokio::select! {
                    _ = retention_stop.changed() => break,
                    _ = tokio::time::sleep(interval) => {
                        if !retention_enabled.load(Ordering::Relaxed) || !retention_admission.snapshot().accepts_new_work() {
                            continue;
                        }
                        let result = match &*retention_storage {
                            Storage::Sqlite(store) => store.for_maintenance().retention_maintenance().await,
                            Storage::Postgres(store) => store.for_maintenance().retention_maintenance().await,
                            Storage::MySql(store) => store.for_maintenance().retention_maintenance().await,
                        };
                        if let Err(error) = result {
                            error.log_background_failure("retention_maintenance_failed");
                        }
                    }
                }
            }
        });
        *self.retention.lock().unwrap() = Some(retention);
        let mut stop = self.stop.subscribe();
        use super::background_rows::goes_on;
        let healthy = self.healthy.clone();
        let repair = self.repair.clone();
        let deaf = match &*storage {
            Storage::Sqlite(store) => store.deaf.clone(),
            Storage::Postgres(store) => store.deaf.clone(),
            Storage::MySql(store) => store.deaf.clone(),
        };
        let passes = async move {
            // Ended Waterline sessions (server#1691) are deleted once a minute.
            let mut last_session_sweep = std::time::Instant::now();
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = tokio::time::sleep(Duration::from_millis(250)) => {
                        if !admission.snapshot().accepts_new_work() {
                            continue;
                        }
                        // One bounded batch per tick. A failed database turn is
                        // retried from durable state, without logging payloads.
                        // Timer and schedule transactions share the cross-node lock with
                        // completion. CPU/deadline performance is unqualified.
                        // Then PHP's maintenance loop (`workflow:v2:repair-pass`),
                        // at most once per repair throttle: run deadlines, task
                        // repair, activity and service-call timeouts.
                        let pass = repair.load(Ordering::Relaxed)
                            .then(|| super::repair_pass::PassRequest { respect_throttle: true, ..Default::default() });
                        let result: Result<()> = async { match &*storage {
                            Storage::Sqlite(store) => { let store = store.for_maintenance(); goes_on("timers", store.fire_due_timers().await)?; goes_on("schedules", store.fire_due_schedules().await)?; if let Some(pass) = &pass { goes_on("repair", store.repair_pass(pass).await.map(|_| ()))?; } Ok(()) },
                            Storage::Postgres(store) => { let store = store.for_maintenance(); goes_on("timers", store.fire_due_timers().await)?; goes_on("schedules", store.fire_due_schedules().await)?; if let Some(pass) = &pass { goes_on("repair", store.repair_pass(pass).await.map(|_| ()))?; } Ok(()) },
                            Storage::MySql(store) => { let store = store.for_maintenance(); goes_on("timers", store.fire_due_timers().await)?; goes_on("schedules", store.fire_due_schedules().await)?; if let Some(pass) = &pass { goes_on("repair", store.repair_pass(pass).await.map(|_| ()))?; } Ok(()) },
                        }}.await;
                        let result = match result {
                            Ok(()) if last_session_sweep.elapsed() >= Duration::from_secs(super::waterline::SESSION_SWEEP_INTERVAL_SECONDS) => {
                                last_session_sweep = std::time::Instant::now();
                                let now = chrono::Utc::now().timestamp_millis();
                                match &*storage {
                                    Storage::Sqlite(store) => store.for_maintenance().sweep_waterline_sessions(now).await,
                                    Storage::Postgres(store) => store.for_maintenance().sweep_waterline_sessions(now).await,
                                    Storage::MySql(store) => store.for_maintenance().sweep_waterline_sessions(now).await,
                                }.map(|_| ())
                            }
                            result => result,
                        };
                        let result = goes_on("sessions", result);
                        // A busy database answers. The next tick tries again.
                        let success = !result.is_err_and(|error| super::storage_faults::transient_reason(&error) == Some("backend_unavailable"));
                        if healthy.swap(success,Ordering::Relaxed) && !success {
                            eprintln!("runtime_scheduler_storage_unavailable");
                        }
                        // Server #1683: run summaries that a crash or an upgrade
                        // left in the outbox, from the first tick after start
                        // on, and then every sweep interval while
                        // DW_ASYNC_RUN_SUMMARY is on.
                        let swept = match &*storage {
                            Storage::Sqlite(store) => { let store = store.for_maintenance(); if store.run_summaries.sweep_due() { Some(store.sweep_run_summary_outbox().await) } else { None } },
                            Storage::Postgres(store) => { let store = store.for_maintenance(); if store.run_summaries.sweep_due() { Some(store.sweep_run_summary_outbox().await) } else { None } },
                            Storage::MySql(store) => { let store = store.for_maintenance(); if store.run_summaries.sweep_due() { Some(store.sweep_run_summary_outbox().await) } else { None } },
                        };
                        if let Some(Err(error)) = swept {
                            error.log_background_failure("run_summary_sweep_failed");
                        }
                    }
                }
            }
        };
        let task = tokio::spawn(async move {
            tokio::select! { () = passes => {}, () = deaf.watch() => {} }
        });
        *self.task.lock().unwrap() = Some(task);
    }

    /// Server #1746: every `RECOVERY_INTERVAL`, the deferred service-call
    /// handlers whose lease has lapsed run again, beside the ticker and under
    /// the same stop. A dispatch needs the runtime's query and update routes,
    /// which the ticker's storage alone does not reach.
    fn start_service_call_recovery(&self, runtime: Runtime) {
        let mut stop = self.stop.subscribe();
        let task = tokio::spawn(async move {
            loop {
                runtime.recover_service_call_dispatches().await;
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = tokio::time::sleep(super::service_calls::handlers::RECOVERY_INTERVAL) => {}
                }
            }
        });
        *self.service_calls.lock().unwrap() = Some(task);
    }

    async fn close(&self) {
        self.stop.send_replace(true);
        let task = self.task.lock().unwrap().take();
        if let Some(task) = task {
            let _ = task.await;
        }
        let retention = self.retention.lock().unwrap().take();
        if let Some(retention) = retention {
            let _ = retention.await;
        }
        let service_calls = self.service_calls.lock().unwrap().take();
        if let Some(service_calls) = service_calls {
            let _ = service_calls.await;
        }

    }
    fn running(&self) -> bool {
        self.task
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    }
}

impl Drop for TimerScheduler {
    fn drop(&mut self) {
        if let Some(task) = self.task.get_mut().unwrap().take() {
            task.abort();
        }
        if let Some(task) = self.service_calls.get_mut().unwrap().take() {
            task.abort();
        }
    }
}

/// How requests authenticate beyond the configured tokens.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AuthOptions {
    /// `DW_AUTH_DRIVER=none`: every request is the anonymous administrator.
    pub(crate) anonymous: bool,
    /// Database runtime credentials authenticate bearer tokens.
    pub(crate) runtime_credentials: bool,
}

macro_rules! delegate {
    ($name:ident($($arg:ident: $ty:ty),* $(,)?) -> $output:ty) => {
        pub(crate) async fn $name(&self, $($arg:$ty),*) -> $output {
            match &*self.storage {
                Storage::Sqlite(store) => store.$name($($arg),*).await,
                Storage::Postgres(store) => store.$name($($arg),*).await,
                Storage::MySql(store) => store.$name($($arg),*).await,
            }
        }
    };
}

impl Runtime {
    pub fn with_external_payload_config(mut self, config: super::ExternalPayloadConfig) -> Self {
        self.external = Arc::new(config);
        self
    }

    pub fn with_observability_context(mut self, enabled: bool) -> Self {
        self.observability_context = enabled;
        self
    }

    pub(super) fn observability_context_enabled(&self) -> bool {
        self.observability_context && !self.auth.anonymous
    }

    /// Allow registered workers to opt in to Avro JSON for provisional activity polls.
    pub fn with_avro_json_activity_poll(mut self, enabled: bool) -> Self {
        self.avro_json_activity_poll = enabled;
        self
    }

    pub(super) fn avro_json_activity_poll_enabled(&self) -> bool {
        self.avro_json_activity_poll && !self.auth.anonymous
    }

    /// Admit Avro JSON `input` on the keyed current-run signal route. The
    /// route still refuses anonymous callers before any conversion.
    pub fn with_avro_json_signal_input(mut self, enabled: bool) -> Self {
        self.avro_json_signal_input = enabled;
        self
    }

    pub(super) fn avro_json_signal_input_enabled(&self) -> bool {
        self.avro_json_signal_input
    }

    /// Admit Avro JSON `input` on the selected-run signal route, under its
    /// own switch. The route still refuses anonymous callers before any
    /// conversion.
    pub fn with_avro_json_selected_run_signal_input(mut self, enabled: bool) -> Self {
        self.avro_json_selected_run_signal_input = enabled;
        self
    }

    pub(super) fn avro_json_selected_run_signal_input_enabled(&self) -> bool {
        self.avro_json_selected_run_signal_input
    }

    /// Admit Avro JSON `signal_input` on the signal-with-start route, under
    /// its own switch. The start `input` keeps the ordinary parser, and the
    /// route still refuses anonymous callers before any conversion.
    pub fn with_avro_json_signal_with_start_input(mut self, enabled: bool) -> Self {
        self.avro_json_signal_with_start_input = enabled;
        self
    }

    pub(super) fn avro_json_signal_with_start_input_enabled(&self) -> bool {
        self.avro_json_signal_with_start_input
    }

    /// Admit Avro JSON `input` on both update routes, current-run and
    /// selected-run, under one switch. The routes still refuse anonymous
    /// callers and unkeyed requests before any conversion.
    pub fn with_avro_json_update_input(mut self, enabled: bool) -> Self {
        self.avro_json_update_input = enabled;
        self
    }

    pub(super) fn avro_json_update_input_enabled(&self) -> bool {
        self.avro_json_update_input
    }

    /// Admit Avro JSON `input` on the message-stream append route under its
    /// own switch. The route still refuses anonymous callers before any
    /// conversion. The stream's byte identity then sees only canonical binary.
    pub fn with_avro_json_message_stream_input(mut self, enabled: bool) -> Self {
        self.avro_json_message_stream_input = enabled;
        self
    }

    pub(super) fn avro_json_message_stream_input_enabled(&self) -> bool {
        self.avro_json_message_stream_input
    }

    /// Admit Avro JSON on the activity-worker write routes (complete, fail
    /// and heartbeat) under their own switch. Authentication still runs
    /// first, and the `none` driver is refused before any conversion.
    pub fn with_avro_json_activity_worker_input(mut self, enabled: bool) -> Self {
        self.avro_json_activity_worker_input = enabled;
        self
    }

    pub(super) fn avro_json_activity_worker_input_enabled(&self) -> bool {
        self.avro_json_activity_worker_input
    }

    /// Admit Avro JSON on the workflow-worker write routes (workflow-task
    /// completion and checkpoint commands, the activity continuation and the
    /// query completion) under their own switch. Authentication still runs
    /// first, and the `none` driver is refused before any conversion.
    pub fn with_avro_json_workflow_worker_input(mut self, enabled: bool) -> Self {
        self.avro_json_workflow_worker_input = enabled;
        self
    }

    pub(super) fn avro_json_workflow_worker_input_enabled(&self) -> bool {
        self.avro_json_workflow_worker_input
    }

    /// Project workflow-task responses to Avro JSON for registrations that
    /// ask (Server #1598, W2). Never under the `none` driver.
    pub fn with_avro_json_workflow_task_responses(mut self, enabled: bool) -> Self {
        self.avro_json_workflow_task_responses = enabled;
        self
    }

    pub(super) fn avro_json_workflow_task_responses_enabled(&self) -> bool {
        self.avro_json_workflow_task_responses && !self.auth.anonymous
    }

    /// The opt-in response projections every worker answer advertises.
    pub(super) fn advertised_projections(&self) -> super::capabilities_digest::Advertise {
        super::capabilities_digest::Advertise {
            activity_arguments: self.avro_json_activity_poll_enabled(),
            workflow_task_responses: self.avro_json_workflow_task_responses_enabled(),
        }
    }

    delegate!(workflow_response_authority(worker_id: &str, token: &str) -> Result<bool>);

    pub(super) fn workflow_response_fallbacks(&self) -> &super::avro_json_workflow_egress::Fallbacks {
        &self.workflow_response_fallbacks
    }

    /// Serve strict Avro JSON activity workers (Server #1598). Native
    /// startup turns this on only with the activity-poll projection and
    /// activity-worker input switches on as well.
    pub fn with_avro_json_strict_activity_workers(mut self, enabled: bool) -> Self {
        self.avro_json_strict_activity_workers = enabled;
        self
    }

    /// The bounds strict decisions use, while strict mode is on.
    pub(super) fn strict_limits(&self) -> Option<super::avro_json_strict::Limits> {
        self.avro_json_strict_activity_workers.then(|| {
            super::avro_json_strict::Limits::new(super::payload_limits::max_payload_bytes(), self.structural.payload_bytes)
        })
    }

    /// Serve strict Avro JSON workflow workers (Server #1598, W3). Native
    /// startup turns this on only with the workflow-worker input and
    /// workflow-task response switches on as well.
    pub fn with_avro_json_strict_workflow_workers(mut self, enabled: bool) -> Self {
        self.avro_json_strict_workflow_workers = enabled;
        let config = enabled.then(|| super::avro_json_strict_workflow::Config::new(
            self.structural.payload_bytes, self.strict_declines.clone()));
        let storage = match &*self.storage {
            Storage::Sqlite(store) => Storage::Sqlite(store.with_strict_workflow(config)),
            Storage::Postgres(store) => Storage::Postgres(store.with_strict_workflow(config)),
            Storage::MySql(store) => Storage::MySql(store.with_strict_workflow(config)),
        };
        self.storage = Arc::new(storage);
        self
    }

    /// The strict phases this server serves.
    pub(super) fn strict_phases(&self) -> super::avro_json_strict::Phases {
        super::avro_json_strict::Phases {
            activity: self.avro_json_strict_activity_workers,
            workflow: self.avro_json_strict_workflow_workers,
        }
    }

    /// The bounds workflow-phase strict decisions use, while that phase is
    /// on and authentication is enforced.
    pub(super) fn strict_workflow_limits(&self) -> Option<super::avro_json_strict::Limits> {
        (self.avro_json_strict_workflow_workers && !self.auth.anonymous).then(|| {
            super::avro_json_strict::Limits::new(super::payload_limits::max_payload_bytes(), self.structural.payload_bytes)
        })
    }

    /// Whether the strict decline counter is exposed: either phase is on.
    pub(super) fn strict_metrics_enabled(&self) -> bool {
        self.avro_json_strict_activity_workers || self.avro_json_strict_workflow_workers
    }

    pub(super) fn strict_declines(&self) -> &super::avro_json_strict::Declines {
        &self.strict_declines
    }

    /// A strict worker's arguments as Avro JSON, or why nothing is sent.
    pub(super) async fn project_strict_activity_poll(
        &self, answer: &Arc<Value>, token: &str, trace: bool, response_growth: usize,
    ) -> std::result::Result<Vec<u8>, super::avro_json_strict::Decline> {
        let budget = super::avro_json_egress::Budget::activity_poll(
            super::payload_limits::max_payload_bytes(), self.structural.payload_bytes, response_growth,
        );
        let codec = self.signal_codec.clone();
        match &*self.storage {
            Storage::Sqlite(store) => store.project_strict_activity_response(answer, token, trace, codec, budget, response_growth).await,
            Storage::Postgres(store) => store.project_strict_activity_response(answer, token, trace, codec, budget, response_growth).await,
            Storage::MySql(store) => store.project_strict_activity_response(answer, token, trace, codec, budget, response_growth).await,
        }
    }

    pub(super) fn activity_poll_avro_json_token<'a>(&self, body: &'a Value) -> Option<&'a str> {
        self.avro_json_activity_poll_enabled()
            .then(|| super::avro_json_egress::registration_token(body))
            .flatten()
    }

    pub(super) async fn project_activity_poll(
        &self, answer: &Arc<Value>, token: &str, projection: super::avro_json_egress::Projection,
        response_growth: usize,
    ) -> Option<Vec<u8>> {
        let budget = super::avro_json_egress::Budget::activity_poll(
            super::payload_limits::max_payload_bytes(), self.structural.payload_bytes, response_growth,
        );
        let codec = self.signal_codec.clone();
        match &*self.storage {
            Storage::Sqlite(store) => store.project_activity_response(answer, token, projection, codec, budget).await,
            Storage::Postgres(store) => store.project_activity_response(answer, token, projection, codec, budget).await,
            Storage::MySql(store) => store.project_activity_response(answer, token, projection, codec, budget).await,
        }
    }

    pub(super) fn take_command_trace_parent(&self, body: &mut Value) -> Option<String> {
        let context = super::observability_context::take(body).filter(|_| self.observability_context_enabled())?;
        super::observability_context::parent(&context).map(str::to_owned)
    }
    pub fn with_query_task_config(mut self, config: super::QueryTaskConfig) -> Self {
        self.queries = Arc::new(config);
        self
    }
    pub fn with_structural_limits(mut self, limits: super::StructuralLimits) -> Self {
        self.structural = limits;
        let enabled = self.avro_json_strict_workflow_workers;
        self.with_avro_json_strict_workflow_workers(enabled)
    }
    /// Exercise the internal producer before publishing worker protocol support.
    #[cfg(debug_assertions)]
    pub fn with_workflow_turn_recording(self) -> Self {
        self.with_workflow_turn_mode(super::workflow_turns::Mode::Fixture)
    }
    /// Qualify the wire behavior with runs enrolled regardless of the cohort.
    #[cfg(debug_assertions)]
    pub fn with_workflow_turn_negotiation(self) -> Self {
        self.with_workflow_turn_mode(super::workflow_turns::Mode::Negotiated)
    }
    /// Enable grouped outcome authoring on the isolated qualification runtime.
    #[cfg(debug_assertions)]
    pub fn with_workflow_group_inputs(self) -> Self {
        self.with_workflow_turn_mode(super::workflow_turns::Mode::GroupedInputFixture)
    }
    /// Qualify plain child outcome applications in a fixture runtime.
    #[cfg(debug_assertions)]
    pub fn with_workflow_child_inputs(self) -> Self {
        self.with_workflow_turn_mode(super::workflow_turns::Mode::ChildInputFixture)
    }
    /// Exercise the producer and portable format before SDK readers qualify.
    #[cfg(debug_assertions)]
    pub fn with_sdk_behavior_flags_fixture(self) -> Self {
        self.with_workflow_turn_mode(super::workflow_turns::Mode::SdkBehaviorFlagsFixture { authoring: true })
    }
    /// Qualify replay of existing flags with authoring disabled.
    #[cfg(debug_assertions)]
    pub fn with_sdk_behavior_flags_replay_fixture(self) -> Self {
        self.with_workflow_turn_mode(super::workflow_turns::Mode::SdkBehaviorFlagsFixture { authoring: false })
    }
    /// Replay and advance runs that already use the logical turn format.
    /// New runs keep the legacy format until enrollment is enabled.
    pub fn with_workflow_turn_replay(self) -> Self {
        self.with_workflow_turn_mode(super::workflow_turns::Mode::Replay)
    }
    /// Enroll new runs when every live workflow poller on their queue can replay turns.
    pub fn with_workflow_turn_rollout(self) -> Self {
        self.with_workflow_turn_mode(super::workflow_turns::Mode::Rolling { group_input_authoring: false })
    }
    /// Enroll new grouped histories on tracked claims by compatible workers.
    pub fn with_group_input_rollout(self) -> Self {
        self.with_workflow_turn_mode(super::workflow_turns::Mode::Rolling { group_input_authoring: true })
    }
    fn with_workflow_turn_mode(mut self, mode: super::workflow_turns::Mode) -> Self {
        let storage = match &*self.storage {
            Storage::Sqlite(store) => Storage::Sqlite(store.with_workflow_turn_mode(mode)),
            Storage::Postgres(store) => Storage::Postgres(store.with_workflow_turn_mode(mode)),
            Storage::MySql(store) => Storage::MySql(store.with_workflow_turn_mode(mode)),
        };
        self.storage = Arc::new(storage);
        self
    }
    pub(super) fn workflow_turn_negotiation(&self) -> bool {
        self.workflow_turn_mode().negotiates()
    }
    pub(super) fn workflow_turn_mode(&self) -> super::workflow_turns::Mode {
        match &*self.storage {
            Storage::Sqlite(store) => store.workflow_turn_mode,
            Storage::Postgres(store) => store.workflow_turn_mode,
            Storage::MySql(store) => store.workflow_turn_mode,
        }
    }
    /// Server #1477: admit the v1 cause chain on remote activity failure
    /// reports. Off by default; reader restrictions on any retained chain
    /// apply whether or not new chains are admitted.
    pub fn with_activity_failure_causes(mut self, enabled: bool) -> Self {
        let storage = match &*self.storage {
            Storage::Sqlite(store) => Storage::Sqlite(store.with_activity_failure_causes(enabled)),
            Storage::Postgres(store) => Storage::Postgres(store.with_activity_failure_causes(enabled)),
            Storage::MySql(store) => Storage::MySql(store.with_activity_failure_causes(enabled)),
        };
        self.storage = Arc::new(storage);
        self
    }
    /// Server #1746 (slice 4): replaces the invocable carriers `open` loaded
    /// from `DW_INVOCABLE_CARRIERS_PATH`. The recovery loop started at open
    /// may already have run a pass: a dispatch whose carrier was not
    /// configured then was left alone, untouched, so this starts a recovery
    /// pass that sends it now.
    pub fn with_invocable_carriers(mut self, carriers: super::invocable_http::Carriers) -> Self {
        let storage = match &*self.storage {
            Storage::Sqlite(store) => Storage::Sqlite(store.with_invocable_carriers(carriers)),
            Storage::Postgres(store) => Storage::Postgres(store.with_invocable_carriers(carriers)),
            Storage::MySql(store) => Storage::MySql(store.with_invocable_carriers(carriers)),
        };
        self.storage = Arc::new(storage);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let runtime = self.clone();
            handle.spawn(async move { runtime.recover_service_call_dispatches().await });
        }
        self
    }

    /// One service-call recovery pass, awaited to its end: every deferred
    /// handler whose lease lapsed runs, or is left alone (Server #1746).
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn run_service_call_recovery_pass(&self) {
        self.recover_service_call_dispatches_and_wait().await;
    }
    pub(super) fn invocable_carriers(&self) -> super::invocable_http::Carriers {
        match &*self.storage {
            Storage::Sqlite(store) => store.carriers(),
            Storage::Postgres(store) => store.carriers(),
            Storage::MySql(store) => store.carriers(),
        }
    }
    pub(super) fn activity_failure_causes_enabled(&self) -> bool {
        match &*self.storage {
            Storage::Sqlite(store) => store.activity_failure_causes,
            Storage::Postgres(store) => store.activity_failure_causes,
            Storage::MySql(store) => store.activity_failure_causes,
        }
    }
    /// The configured history page sizes (DW_HISTORY_PAGE_SIZE_DEFAULT and _MAX).
    pub(super) fn history_pages(&self) -> super::history_pages::HistoryPages {
        self.queries.history_pages()
    }
    /// The wait of a workflow or activity poll that names none
    /// (DW_WORKER_POLL_TIMEOUT).
    pub(super) fn worker_poll_wait(&self) -> u64 {
        u64::try_from(self.queries.worker_poll_timeout_seconds).unwrap_or(0)
    }
    #[cfg(test)]
    pub(super) fn storage_for_tests(&self) -> &Storage {
        &self.storage
    }
    /// A query-task poll's default wait (`queryPollTimeoutSeconds`).
    pub(super) fn query_poll_wait(&self) -> u64 {
        self.worker_poll_wait().min(u64::try_from(self.queries.poll_timeout_seconds.max(1)).unwrap_or(1))
    }
    /// Immutable configured-token cohort. Database transitions and scheduler
    /// stay shared; configuring credentials does not mutate process state.
    pub fn with_role_tokens(
        mut self,
        worker: Option<String>,
        operator: Option<String>,
        admin: Option<String>,
    ) -> Self {
        self.role_tokens = [worker, operator, admin]
            .map(|token| token.filter(|value| !value.is_empty()).map(Arc::from));
        self
    }

    /// The scrape-only `metrics` credential (`DW_METRICS_TOKEN`, Server #534).
    pub fn with_metrics_token(mut self, token: Option<String>) -> Self {
        self.metrics_token = token.filter(|value| !value.is_empty()).map(Arc::from);
        self
    }

    /// The read-only `viewer` credential (`DW_VIEWER_TOKEN`, server#1691).
    pub fn with_viewer_token(mut self, token: Option<String>) -> Self {
        self.viewer_token = token.filter(|value| !value.is_empty()).map(Arc::from);
        self
    }

    /// Serves Waterline sessions and the cookie API mount (server#1691), or
    /// none of `DW_WATERLINE_PATH` with `None`.
    pub fn with_waterline(mut self, settings: Option<super::WaterlineSettings>) -> Self {
        self.waterline = settings.map(Arc::new);
        self
    }

    /// Serves `ui` under the Waterline base path (server#1691).
    pub fn with_waterline_ui(mut self, ui: Option<super::WaterlineUi>) -> Self {
        self.waterline_ui = ui.map(Arc::new);
        self
    }

    /// Replaces the storage admission settings (Server #951) for this
    /// runtime's request guard, polls and maintenance loop.
    pub fn with_storage_admission(self, settings: super::storage_admission::Settings) -> Self {
        self.storage_admission().set(settings);
        self
    }

    /// Replaces the long-poll capacity settings (Server #982) for every
    /// namespace's polls on this node.
    pub fn with_poll_capacity(self, settings: super::poll_capacity::Settings) -> Self {
        match &*self.storage {
            Storage::Sqlite(store) => store.poll_capacity.set(settings, store.pool.options().get_max_connections()),
            Storage::Postgres(store) => store.poll_capacity.set(settings, store.pool.options().get_max_connections()),
            Storage::MySql(store) => store.poll_capacity.set(settings, store.pool.options().get_max_connections()),
        }
        self
    }

    pub(super) fn storage_admission(&self) -> Arc<super::storage_admission::StorageAdmission> {
        match &*self.storage {
            Storage::Sqlite(store) => store.storage_admission.clone(),
            Storage::Postgres(store) => store.storage_admission.clone(),
            Storage::MySql(store) => store.storage_admission.clone(),
        }
    }

    pub fn with_auth_options(mut self, anonymous: bool, runtime_credentials: bool) -> Self {
        self.auth = AuthOptions { anonymous, runtime_credentials };
        self
    }

    pub fn with_auth_guard(mut self, settings: super::AuthGuardSettings) -> Self {
        self.auth_guard = Arc::new(super::auth_guard::AuthGuard::new(settings));
        self
    }

    #[doc(hidden)]
    pub fn auth_guard_negative_cache_contains(&self, token: &str) -> bool {
        let hash = super::runtime_credentials::token_hash(token);
        self.auth_guard.is_negatively_cached(&hash)
    }

    fn validate_token(token: &str) -> Result<()> {
        if token.trim().is_empty() {
            return Err(refuse(
                StatusCode::BAD_REQUEST,
                "invalid_development_configuration",
            ));
        }
        Ok(())
    }

    /// Turns the maintenance loop's repair pass on or off for this runtime,
    /// as `DW_V2_MATCHING_ROLE_QUEUE_WAKE` does at startup. Timers, schedules
    /// and deadlines still fire.
    pub fn set_maintenance_repair(&self, enabled: bool) {
        self.scheduler.repair.store(enabled, Ordering::Relaxed);
    }

    /// One maintenance retention turn over every namespace, as the
    /// maintenance loop runs each minute (Server #633).
    pub async fn retention_maintenance(&self) -> Result<()> {
        match &*self.storage {
            Storage::Sqlite(store) => store.retention_maintenance().await,
            Storage::Postgres(store) => store.retention_maintenance().await,
            Storage::MySql(store) => store.retention_maintenance().await,
        }
    }

    pub async fn open(database: &str, token: String) -> Result<Self> {
        Self::open_database(DatabaseOptions::Sqlite(database), token, None).await
    }

    pub async fn open_postgres(options: PgConnectOptions, token: String) -> Result<Self> {
        Self::open_database(DatabaseOptions::Postgres(options), token, None).await
    }

    pub async fn open_mysql(options: MySqlConnectOptions, token: String) -> Result<Self> {
        Self::open_database(DatabaseOptions::MySql(options), token, None).await
    }

    /// Opens a SQLite runtime with these invocable carriers in place of `DW_INVOCABLE_CARRIERS_PATH`'s,
    /// set before the service-call recovery loop starts (Server #1746).
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn open_with_invocable_carriers(
        database: &str,
        token: String,
        carriers: super::invocable_http::Carriers,
    ) -> Result<Self> {
        Self::open_database(DatabaseOptions::Sqlite(database), token, Some(carriers)).await
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn open_postgres_with_invocable_carriers(
        options: PgConnectOptions,
        token: String,
        carriers: super::invocable_http::Carriers,
    ) -> Result<Self> {
        Self::open_database(DatabaseOptions::Postgres(options), token, Some(carriers)).await
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn open_mysql_with_invocable_carriers(
        options: MySqlConnectOptions,
        token: String,
        carriers: super::invocable_http::Carriers,
    ) -> Result<Self> {
        Self::open_database(DatabaseOptions::MySql(options), token, Some(carriers)).await
    }

    /// Runs one synchronous maintenance pass (due timers, due schedules, and an
    /// unthrottled repair pass) for deterministic simulation tests (Server #1960).
    /// Deadlines are judged by its own start, as if a pass had come before it.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn simulation_maintenance_tick(&self) -> Result<()> {
        let pass = super::repair_pass::PassRequest {
            respect_throttle: false,
            ..Default::default()
        };
        match &*self.storage {
            Storage::Sqlite(store) => {
                let store = store.for_maintenance();
                store.deaf.pass(super::store::now());
                store.fire_due_timers().await?;
                store.fire_due_schedules().await?;
                store.repair_pass(&pass).await?;
                Ok(())
            }
            Storage::Postgres(store) => {
                let store = store.for_maintenance();
                store.deaf.pass(super::store::now());
                store.fire_due_timers().await?;
                store.fire_due_schedules().await?;
                store.repair_pass(&pass).await?;
                Ok(())
            }
            Storage::MySql(store) => {
                let store = store.for_maintenance();
                store.deaf.pass(super::store::now());
                store.fire_due_timers().await?;
                store.fire_due_schedules().await?;
                store.repair_pass(&pass).await?;
                Ok(())
            }
        }
    }

    /// The registration token `worker_id` got last, for tests that act as the
    /// worker without keeping it.
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn current_registration_token(&self, namespace: &str, worker_id: &str) -> Result<Option<String>> {
        match &*self.storage {
            Storage::Sqlite(store) => store.registration_token(namespace, worker_id).await,
            Storage::Postgres(store) => store.registration_token(namespace, worker_id).await,
            Storage::MySql(store) => store.registration_token(namespace, worker_id).await,
        }
    }

    async fn open_database(
        database: DatabaseOptions<'_>,
        token: String,
        invocable_carriers: Option<super::invocable_http::Carriers>,
    ) -> Result<Self> {
        Self::validate_token(&token)?;
        let external = super::ExternalPayloadConfig::from_env()?;
        let queries = super::QueryTaskConfig::from_env();
        let poll_sweeps = super::poll_sweeps::Config::from_env();
        let limit = super::memo_limits::configured_limit();
        let structural = super::StructuralLimits::from_env();
        let history_budget = super::history_budget::Config::from_env();
        let search_attribute_limit = super::search_attributes::configured_limit();
        let default_history_retention_days = crate::settings::integer("DW_HISTORY_RETENTION_DAYS").unwrap_or(super::store::DEFAULT_RETENTION_DAYS);
        let repair_loop_throttle_seconds = crate::settings::integer("DW_V2_TASK_REPAIR_LOOP_THROTTLE_SECONDS")
            .map_or(super::repair_pass::DEFAULT_LOOP_THROTTLE_SECONDS, i64::unsigned_abs);
        // Server #1746 (slice 4): the operator's invocable carriers, in the
        // store before the service-call recovery loop starts, so the loop's
        // first pass already sees them. `main` validates the same file
        // first, with an error that names the rule.
        let invocable_carriers = match invocable_carriers {
            Some(carriers) => carriers,
            None => super::invocable_http::Carriers::from_env()
                .map_err(|_| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_invocable_carriers_configuration"))?,
        };
        let invocable_carriers = Arc::new(std::sync::RwLock::new(invocable_carriers));

        macro_rules! configure_store {
            ($pool:expr) => {{
                let mut store = Store::new($pool).with_maintenance_pool();
                store.memo_size_limit = limit;
                store.search_attribute_limit = search_attribute_limit;
                store.default_history_retention_days = default_history_retention_days;
                store.repair_loop_throttle_seconds = repair_loop_throttle_seconds;
                store.invocable_carriers = invocable_carriers.clone();
                store.history_budget = history_budget;
                store.workflow_task_lease_seconds = queries.workflow_task_lease_seconds;
                store.activity_task_lease_seconds = queries.activity_task_lease_seconds;
                store.update_wait_seconds = queries.update_wait_completion_timeout_seconds;
                store.worker_stale_after_seconds = queries.worker_stale_after_seconds;
                store.worker_registration_retention_seconds = queries.worker_registration_retention_seconds;
                store.workflow_task_recovery_scan_limit = queries.workflow_task_recovery_scan_limit;
                store.poll_sweep_config = poll_sweeps;
                store.storage_admission = Arc::new(super::storage_admission::StorageAdmission::new(super::storage_admission::Settings::from_env()));
                store.poll_capacity = Arc::new(super::poll_capacity::PollCapacity::new(
                    super::poll_capacity::Settings::from_env(),
                    store.pool.options().get_max_connections(),
                ));
                store
            }};
        }

        let storage = match database {
            DatabaseOptions::Sqlite(path) => Storage::Sqlite(configure_store!(sqlite::open(path).await?)),
            DatabaseOptions::Postgres(options) => {
                Storage::Postgres(configure_store!(PostgresStorage::open(options).await?.into_pool()))
            }
            DatabaseOptions::MySql(options) => {
                Storage::MySql(configure_store!(MySqlStorage::open(options).await?.into_pool()))
            }
        };
        Self::from_storage(storage, token, external, queries, structural).await
    }

    async fn from_storage(
        storage: Storage,
        token: String,
        external: super::ExternalPayloadConfig,
        queries: super::QueryTaskConfig,
        structural: super::StructuralLimits,
    ) -> Result<Self> {
        let runtime = Self {
            storage: Arc::new(storage),
            token: token.into(),
            role_tokens: [None, None, None],
            metrics_token: None,
            viewer_token: None,
            waterline: None,
            waterline_ui: None,
            auth: AuthOptions::default(),
            auth_guard: Arc::new(super::auth_guard::AuthGuard::new(super::AuthGuardSettings::default())),
            scheduler: Arc::new(TimerScheduler::new()),
            signal_codec: Arc::new(Semaphore::new(1)),
            transition_codec: Arc::new(Semaphore::new(1)),
            external: Arc::new(external),
            queries: Arc::new(queries),
            structural,
            observability_context: false,
            avro_json_activity_poll: false,
            avro_json_signal_input: false,
            avro_json_selected_run_signal_input: false,
            avro_json_signal_with_start_input: false,
            avro_json_update_input: false,
            avro_json_message_stream_input: false,
            avro_json_activity_worker_input: false,
            avro_json_workflow_worker_input: false,
            avro_json_workflow_task_responses: false,
            workflow_response_fallbacks: Default::default(),
            avro_json_strict_activity_workers: false,
            avro_json_strict_workflow_workers: false,
            strict_declines: Default::default(),
        };
        runtime.verify_ready().await?;
        if let Err(error) = runtime.initialize_namespace_registry().await {
            runtime.close().await;
            return Err(error);
        }
        match &*runtime.storage {
            Storage::Sqlite(store) => store.note_an_outage_before_the_start().await?,
            Storage::Postgres(store) => store.note_an_outage_before_the_start().await?,
            Storage::MySql(store) => store.note_an_outage_before_the_start().await?,
        }
        runtime.scheduler.start(runtime.storage.clone());
        // Server #1746: deferred service-call handlers whose lease lapsed. The
        // loop's runtime has its own idle scheduler, so the loop does not
        // keep this one alive.
        runtime.scheduler.start_service_call_recovery(Runtime { scheduler: Arc::new(TimerScheduler::new()), ..runtime.clone() });

        Ok(runtime)
    }

    async fn verify_ready(&self) -> Result<()> {
        if !self.storage_ready().await {
            self.close().await;
            return Err(refuse(
                StatusCode::CONFLICT,
                "incomplete_development_schema",
            ));
        }
        Ok(())
    }

    /// The Server is told to stop: held polls end empty, so that it stops at
    /// once and hands out no task whose result couldn't be delivered.
    pub fn end_polls(&self) {
        match &*self.storage {
            Storage::Sqlite(store) => store.end_polls(),
            Storage::Postgres(store) => store.end_polls(),
            Storage::MySql(store) => store.end_polls(),
        }
    }

    pub async fn close(&self) {
        self.scheduler.close().await;
        match &*self.storage {
            Storage::Sqlite(store) => store.close().await,
            Storage::Postgres(store) => store.close().await,
            Storage::MySql(store) => store.close().await,
        }
    }

    #[cfg(test)]
    pub(super) fn sqlite_store(&self) -> &super::store::Store<sqlx::Sqlite> {
        match &*self.storage {
            Storage::Sqlite(store) => store,
            Storage::Postgres(_) | Storage::MySql(_) => panic!("SQLite-only store test"),
        }
    }

    #[cfg(test)]
    pub(crate) fn sqlite_pool(&self) -> &sqlx::SqlitePool {
        match &*self.storage {
            Storage::Sqlite(store) => &store.pool,
            Storage::Postgres(_) | Storage::MySql(_) => panic!("SQLite-only schema test"),
        }
    }

    pub(crate) async fn schema_ready(&self) -> bool {
        if !self.scheduler.running() || !self.scheduler.healthy.load(Ordering::Relaxed) {
            return false;
        }
        self.storage_ready().await
    }
    async fn storage_ready(&self) -> bool {
        match &*self.storage {
            Storage::Sqlite(store) => store.schema_ready().await,
            Storage::Postgres(store) => store.schema_ready().await,
            Storage::MySql(store) => store.schema_ready().await,
        }
    }
    pub(super) fn in_namespace(&self, namespace: &str) -> Self {
        // A runtime already in `namespace`. A runtime in another namespace
        // asking for `default` (a service call's target, Server #1746) gets
        // `default`, not itself.
        if namespace == self.namespace() {
            return self.clone();
        }
        let storage = match &*self.storage {
            Storage::Sqlite(store) => Storage::Sqlite(store.in_namespace(namespace)),
            Storage::Postgres(store) => Storage::Postgres(store.in_namespace(namespace)),
            Storage::MySql(store) => Storage::MySql(store.in_namespace(namespace)),
        };
        Self {
            storage: Arc::new(storage),
            token: self.token.clone(),
            role_tokens: self.role_tokens.clone(),
            metrics_token: self.metrics_token.clone(),
            viewer_token: self.viewer_token.clone(),
            waterline: self.waterline.clone(),
            waterline_ui: self.waterline_ui.clone(),
            auth: self.auth,
            auth_guard: self.auth_guard.clone(),
            scheduler: self.scheduler.clone(),
            signal_codec: self.signal_codec.clone(),
            transition_codec: self.transition_codec.clone(),
            external: self.external.clone(),
            queries: self.queries.clone(),
            structural: self.structural,
            observability_context: self.observability_context,
            avro_json_activity_poll: self.avro_json_activity_poll,
            avro_json_signal_input: self.avro_json_signal_input,
            avro_json_selected_run_signal_input: self.avro_json_selected_run_signal_input,
            avro_json_signal_with_start_input: self.avro_json_signal_with_start_input,
            avro_json_update_input: self.avro_json_update_input,
            avro_json_message_stream_input: self.avro_json_message_stream_input,
            avro_json_activity_worker_input: self.avro_json_activity_worker_input,
            avro_json_workflow_worker_input: self.avro_json_workflow_worker_input,
            avro_json_workflow_task_responses: self.avro_json_workflow_task_responses,
            workflow_response_fallbacks: self.workflow_response_fallbacks.clone(),
            avro_json_strict_activity_workers: self.avro_json_strict_activity_workers,
            avro_json_strict_workflow_workers: self.avro_json_strict_workflow_workers,
            strict_declines: self.strict_declines.clone(),
        }
    }
    pub(super) fn namespace(&self) -> &str {
        match &*self.storage {
            Storage::Sqlite(store) => &store.namespace,
            Storage::Postgres(store) => &store.namespace,
            Storage::MySql(store) => &store.namespace,
        }
    }
    delegate!(initialize_namespace_registry() -> Result<()>);
    delegate!(create_waterline_session(session: &super::waterline_sessions::SessionRecord, replaces: Option<&str>) -> Result<()>);
    delegate!(waterline_session(id_hash: &str, now: i64) -> Result<Option<super::waterline_sessions::SessionRecord>>);
    delegate!(touch_waterline_session(id_hash: &str, now: i64, idle_expires_at: i64) -> Result<()>);
    delegate!(delete_waterline_session(id_hash: &str) -> Result<()>);
    /// Deletes every expired Waterline session now, as the maintenance loop
    /// does once a minute. For tests.
    #[doc(hidden)]
    pub async fn sweep_waterline_sessions(&self) -> Result<u64> {
        let now = chrono::Utc::now().timestamp_millis();
        match &*self.storage {
            Storage::Sqlite(store) => store.sweep_waterline_sessions(now).await,
            Storage::Postgres(store) => store.sweep_waterline_sessions(now).await,
            Storage::MySql(store) => store.sweep_waterline_sessions(now).await,
        }
    }
    delegate!(runtime_credential_principal_for_hash(token_hash: &str) -> Result<Option<super::runtime_credentials::Principal>>);
    delegate!(namespace_exists(name: &str) -> Result<bool>);
    delegate!(list_staged_workflow_patches(queue: &str) -> Result<Value>);
    delegate!(update_staged_workflow_patch(queue: &str, change_id: &str, operation: super::staged_patch_rollouts::Operation, actor: Value) -> Result<Value>);
    delegate!(list_namespaces() -> Result<Value>);
    delegate!(describe_namespace(name: &str) -> Result<Value>);
    delegate!(operator_metrics(config: &super::operator_metrics::MetricsConfig) -> Result<Value>);
    delegate!(cluster_structural_limits(config: &super::operator_metrics::MetricsConfig) -> Result<Value>);
    delegate!(system_health(config: &super::operator_metrics::MetricsConfig) -> Result<(bool, Value)>);
    delegate!(operator_dashboard(config: &super::operator_metrics::MetricsConfig, bounded: bool, types: Option<&[String]>) -> Result<Value>);
    delegate!(repair_status() -> Result<Value>);
    delegate!(repair_pass(request: &super::repair_pass::PassRequest) -> Result<Value>);
    delegate!(system_metrics() -> Result<Value>);
    delegate!(prometheus_metrics() -> Result<Value>);
    delegate!(prometheus_exposition() -> Result<String>);
    delegate!(payload_cleanup_status(config: &super::operator_metrics::MetricsConfig) -> Result<Value>);
    /// Reclaim each registered object through its original storage binding.
    pub(crate) async fn payload_cleanup_pass(&self, limit: i64) -> Result<Value> {
        let retention = self.external.abandoned_seconds;
        match &*self.storage {
            Storage::Sqlite(store) => store.payload_cleanup_pass(limit, retention).await,
            Storage::Postgres(store) => store.payload_cleanup_pass(limit, retention).await,
            Storage::MySql(store) => store.payload_cleanup_pass(limit, retention).await,
        }
    }
    delegate!(change_backup_hold(action: super::backup_hold::Action, request: &super::backup_hold::Request) -> Result<Value>);
    delegate!(backup_hold_status(owner: Option<&str>) -> Result<Value>);
    delegate!(retention_status(limit: i64) -> Result<Value>);
    delegate!(retention_pass(limit: i64, run_ids: Vec<String>) -> Result<(Value, bool)>);
    delegate!(activity_timeout_status(limit: i64) -> Result<Value>);
    delegate!(activity_timeout_pass(limit: i64, ids: Vec<String>) -> Result<(Value, bool)>);
    delegate!(create_namespace(body: Value) -> Result<Value>);
    delegate!(list_search_attributes() -> Result<Value>);
    delegate!(list_runtime_credentials() -> Result<Value>);
    delegate!(show_runtime_credential(id: &str) -> Result<Value>);
    delegate!(revoke_runtime_credential(id: &str) -> Result<Value>);

    pub(crate) async fn runtime_credential_principal(&self, token: &str) -> Result<Option<super::runtime_credentials::Principal>> {
        let hash = super::runtime_credentials::token_hash(token);
        if self.auth_guard.is_negatively_cached(&hash) {
            return Ok(None);
        }
        let principal = self.runtime_credential_principal_for_hash(&hash).await?;
        if principal.is_none() {
            self.auth_guard.cache_negative_token(&hash);
        }
        Ok(principal)
    }

    pub(crate) async fn upsert_runtime_credential(&self, id: &str, body: Value) -> Result<(axum::http::StatusCode, Value)> {
        let token_hash = body["token"]
            .as_str()
            .filter(|token| !token.is_empty())
            .map(super::runtime_credentials::token_hash);
        let result = match &*self.storage {
            Storage::Sqlite(store) => store.upsert_runtime_credential(id, body).await,
            Storage::Postgres(store) => store.upsert_runtime_credential(id, body).await,
            Storage::MySql(store) => store.upsert_runtime_credential(id, body).await,
        }?;
        if let Some(hash) = token_hash {
            self.auth_guard.invalidate_negative_token(&hash);
        }
        Ok(result)
    }

    pub(crate) async fn rotate_runtime_credential(&self, id: &str, body: Value) -> Result<Value> {
        let token_hash = body["token"]
            .as_str()
            .filter(|token| !token.is_empty())
            .map(super::runtime_credentials::token_hash);
        let result = match &*self.storage {
            Storage::Sqlite(store) => store.rotate_runtime_credential(id, body).await,
            Storage::Postgres(store) => store.rotate_runtime_credential(id, body).await,
            Storage::MySql(store) => store.rotate_runtime_credential(id, body).await,
        }?;
        if let Some(hash) = token_hash {
            self.auth_guard.invalidate_negative_token(&hash);
        }
        Ok(result)
    }
    delegate!(
        storage_test_round_trip(
            local: &crate::external_payload::LocalStorage,
            reference: crate::external_payload::Reference,
            payload: Vec<u8>,
            max_bytes: u64,
            workers: Arc<Semaphore>,
        ) -> Result<std::result::Result<(), super::external_registry::StorageStepFailure>>
    );
    delegate!(create_search_attribute(body: Value) -> Result<Value>);
    delegate!(delete_search_attribute(name: &str) -> Result<Value>);
    delegate!(set_external_policy(name: &str, body: Value) -> Result<Value>);
    delegate!(service_request_plan(caller: &super::runtime_credentials::Principal, caller_namespace: &str, target_namespace: &str,
        names: [&str; 3], key: Option<&str>, mode_override: Option<&str>) -> Result<super::service_calls::requests::Plan>);
    delegate!(update_namespace(name: &str, body: Value) -> Result<Value>);
    delegate!(retention_plan(name: &str, request: super::retention_plan::PlanRequest) -> Result<Value>);
    delegate!(apply_retention_plan(name: &str, request: super::retention_plan::ApplyRequest) -> Result<Value>);
    delegate!(delete_namespace(name: &str) -> Result<Value>);
    delegate!(
        upload_external_local(
            local: crate::external_payload::LocalStorage,
            expected: crate::external_payload::Reference,
            snapshot: crate::external_payload::Snapshot,
            expires: chrono::DateTime<chrono::Utc>,
            quota: super::external_config::Quota,
        ) -> Result<crate::external_payload::Reference>
    );
    delegate!(
        upload_external_transport(
            local: crate::external_payload::LocalStorage,
            expected: crate::external_payload::Reference,
            snapshot: crate::external_payload::Snapshot,
            expires: chrono::DateTime<chrono::Utc>,
            quota: super::external_config::Quota,
        ) -> Result<crate::external_payload::Reference>
    );
    delegate!(
        external_payload_for_fetch(
            expected: &crate::external_payload::Reference,
        ) -> Result<super::external_registry::RegisteredPayload>
    );
    delegate!(
        external_payload_storage(
            expected: &crate::external_payload::Reference,
            uri: &str,
        ) -> Result<crate::external_payload::LocalStorage>
    );
    delegate!(
        authorize_completion_upload(
            context: &super::activity_completion_uploads::Context,
            expected: &crate::external_payload::Reference,
        ) -> Result<Option<crate::external_payload::Reference>>
    );
    delegate!(
        upload_activity_completion(
            local: crate::external_payload::LocalStorage,
            expected: crate::external_payload::Reference,
            snapshot: crate::external_payload::Snapshot,
            expires: chrono::DateTime<chrono::Utc>,
            quota: super::external_config::Quota,
            context: super::activity_completion_uploads::Context,
            max_bytes: u64,
            retention: i64,
        ) -> Result<crate::external_payload::Reference>
    );
    delegate!(mark_external_fetched(expected: &crate::external_payload::Reference) -> Result<()>);
    delegate!(database_live() -> bool);
    /// The arguments in a plain JSON `input`, encoded
    /// (`super::start_request::plain_arguments`). `None` for an envelope.
    async fn plain_arguments(&self, body: &Value) -> Result<Option<String>> {
        super::input_envelope::check(body)?;
        let Some(arguments) = super::start_request::plain_arguments(body) else {
            return Ok(None);
        };
        let arguments = arguments.into_iter().map(super::plain_input::ordered).collect();
        let blob = super::queries::encode_ordered_arguments(
            self.signal_codec.clone(),
            crate::codec::OrderedValue::Array(arguments),
        )
        .await?;
        Ok(Some(blob))
    }

    /// A signal, update or query's arguments: the plain input encoded, or the
    /// envelope's blob.
    pub(super) async fn command_arguments(&self, body: &Value) -> Result<String> {
        match self.plain_arguments(body).await? {
            Some(blob) => Ok(blob),
            None => super::envelope(body, "input"),
        }
    }

    /// `resolveWorkflowTaskCommandPayloadReferences`: each command payload
    /// must decode as one Avro value, checked in command and field order.
    async fn check_command_payloads(&self, body: &Value) -> Result<()> {
        use super::command_payloads::{Check, UNDECODABLE, invalid};
        let checks = super::command_payloads::checks(body);
        if checks.is_empty() {
            return Ok(());
        }
        // Completion work uses the transition codec, never read capacity.
        // The permit is released before the completion takes its own.
        let permit = self.transition_codec.clone().acquire_owned().await
            .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let codec = crate::codec::ValueCodec::new()
                .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?;
            for check in checks {
                match check {
                    Check::Decode { field, blob, allow_protected } => {
                        if allow_protected && let Some(protected) = crate::codec::protected_frame(&blob) {
                            protected.map_err(|error| invalid(&field, &error.to_string()))?;
                        } else if let Err(error) = codec.decode(&blob) {
                            return Err(match error {
                                crate::codec::CodecError::TooManyLevels => invalid(&field, &error.to_string()),
                                _ => invalid(&field, UNDECODABLE),
                            });
                        }
                    }
                    Check::Refuse(error) => return Err(error),
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?
    }

    /// `AvroPayloadEnvelopeResolver::assertSerializedPayload`'s test: whether
    /// `blob` is one complete Avro value, decoded under the transition codec.
    pub(super) async fn avro_value_decodes(&self, blob: String) -> Result<bool> {
        let permit = self.transition_codec.clone().acquire_owned().await
            .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let codec = crate::codec::ValueCodec::new()
                .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?;
            Ok(codec.decode(&blob).is_ok())
        })
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?
    }

    /// Refuses an envelope blob the codec cannot decode, with PHP's message.
    async fn decodable(&self, blob: &Value, allow_protected: bool) -> Result<()> {
        let Some(blob) = blob.as_str().map(str::to_owned) else {
            return Ok(());
        };
        let permit = self.signal_codec.clone().acquire_owned().await
            .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if allow_protected && let Some(protected) = crate::codec::protected_frame(&blob) {
                return protected.map_err(|error| super::input_envelope::undecodable(&blob, &error));
            }
            let codec = crate::codec::ValueCodec::new()
                .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?;
            codec.decode(&blob).map(drop).map_err(|error| super::input_envelope::undecodable(&blob, &error))
        })
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?
    }

    /// Check an opaque frame where the ordinary route already handles plain values.
    async fn check_protected_payload(&self, blob: &str) -> Result<bool> {
        if !crate::codec::protected_prefix(blob.as_bytes()) {
            return Ok(false);
        }
        let blob = blob.to_owned();
        let permit = self.signal_codec.clone().acquire_owned().await
            .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            crate::codec::validate_protected(blob.as_bytes())
                .map(|()| true)
                .map_err(|_| refuse(StatusCode::UNPROCESSABLE_ENTITY, "payload_envelope_unsupported"))
        })
        .await
        .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "signal_codec_unavailable"))?
    }

    #[cfg(test)]
    pub(crate) async fn start(&self, body: Value, context: Option<Value>) -> Result<Value> {
        self.start_with_observability_context(body, context, None).await
    }

    pub(super) async fn start_with_observability_context(
        &self, body: Value, context: Option<Value>, observability_context: Option<Value>,
    ) -> Result<Value> {
        let origin = if self.observability_context_enabled() { observability_context } else { None };
        self.start_command(body, context, false, origin).await
    }
    /// A bridge adapter's start: the store decides the draining queue and the
    /// instance reservation under the transition lock (`Store::bridge_start`).
    pub(crate) async fn bridge_start(&self, body: Value, context: Value) -> Result<Value> {
        self.start_command(body, Some(context), true, None).await
    }
    async fn start_command(
        &self, body: Value, context: Option<Value>, bridge: bool, observability_context: Option<Value>,
    ) -> Result<Value> {
        let (body, memo, external) = self.prepare_start(body, bridge).await?;
        match (&*self.storage, bridge) {
            (Storage::Sqlite(store), false) => store.start_with_observability_context(body, memo, external, context, observability_context).await,
            (Storage::Postgres(store), false) => store.start_with_observability_context(body, memo, external, context, observability_context).await,
            (Storage::MySql(store), false) => store.start_with_observability_context(body, memo, external, context, observability_context).await,
            (Storage::Sqlite(store), true) => store.bridge_start(body, memo, external, context).await,
            (Storage::Postgres(store), true) => store.bridge_start(body, memo, external, context).await,
            (Storage::MySql(store), true) => store.bridge_start(body, memo, external, context).await,
        }
    }
    /// A start request validated and its input, memo and external reference
    /// prepared, as the start route prepares them before storage.
    async fn prepare_start(
        &self,
        body: Value,
        bridge: bool,
    ) -> Result<(Value, super::memos::PreparedMemo, Option<super::external_resolution::PreparedExternal>)> {
        // PHP validates the request before it reads the memo or the input.
        let mut body = super::validation::request_fields(body);
        super::input_envelope::transport(&body)?;
        super::start_request::validate(&body)?;
        match self.plain_arguments(&body).await? {
            Some(blob) => body["input"] = json!({"codec": "avro", "blob": blob}),
            // PHP 2.5.14 answers an undecodable start blob with a 500
            // (server#601); native refuses it as PHP's signal does.
            None => self.decodable(&body["input"]["blob"], !bridge).await?,
        }
        let memo =
            super::memos::prepare_initial(self.signal_codec.clone(), body["memo"].clone()).await?;
        let external = if bridge {
            self.prepare_external(&body["input"]).await?
        } else {
            self.prepare_protected_boundary_external(&body["input"]).await?
        };
        Ok((body, memo, external))
    }
    /// `ActivityController::start`: validates like PHP, then starts the
    /// activity in its own host run.
    pub(crate) async fn start_standalone_activity(&self, body: Value, context: Value) -> Result<Value> {
        let mut body = super::validation::request_fields(body.clone());
        let request = super::standalone_activities::start_request(&body)?;
        // `AvroPayloadEnvelopeResolver::resolve`: no input stores none; plain
        // values are encoded; an external reference is retained.
        let input = body.get("input").is_some_and(|input| !input.is_null());
        let mut external = None;
        if input {
            super::input_envelope::transport(&body)?;
            match self.plain_arguments(&body).await? {
                Some(blob) => body["input"] = json!({"codec": "avro", "blob": blob}),
                None => {
                    external = self.prepare_external(&body["input"]).await?;
                    if external.is_none() {
                        self.decodable(&body["input"]["blob"], false).await?;
                    }
                }
            }
        }
        let arguments = match &external {
            Some(prepared) => Some(prepared.stored()),
            None if input => Some(super::envelope(&body, "input")?),
            None => None,
        };
        let started = match &*self.storage {
            Storage::Sqlite(store) => store.start_standalone_activity(request, arguments, external, context).await?,
            Storage::Postgres(store) => store.start_standalone_activity(request, arguments, external, context).await?,
            Storage::MySql(store) => store.start_standalone_activity(request, arguments, external, context).await?,
        };
        if started["outcome"] != "returned_existing_active" {
            return Ok(started);
        }
        // `use-existing` (Server #590): the running activity, in the start
        // response's shape, as it stands now.
        let activity_id = started["activity_id"].as_str().unwrap_or_default();
        let view = self.standalone_activity(activity_id).await?;
        let mut existing = json!({"outcome":"returned_existing_active","command_status":"accepted","command_source":"control_plane"});
        for key in ["activity_id", "activity_execution_id", "workflow_id", "workflow_run_id", "workflow_type", "activity_type",
            "activity_class", "task_queue", "namespace", "status", "payload_codec", "started_at",
            "schedule_to_start_deadline_at", "schedule_to_close_deadline_at"] {
            existing[key] = view[key].clone();
        }
        Ok(existing)
    }

    /// `ActivityController::show`.
    pub(crate) async fn standalone_activity(&self, activity_id: &str) -> Result<Value> {
        let (host, execution) = match &*self.storage {
            Storage::Sqlite(store) => store.standalone_host(activity_id).await?,
            Storage::Postgres(store) => store.standalone_host(activity_id).await?,
            Storage::MySql(store) => store.standalone_host(activity_id).await?,
        };
        let attempts = self.standalone_attempts(&host, &execution).await?;
        let mut view = json!({"activity_id":host["workflow_instance_id"],"workflow_id":host["workflow_instance_id"],
            "workflow_run_id":host["id"],"workflow_type":host["workflow_type"],"namespace":self.namespace(),
            "activity_type":execution["activity_type"],"activity_class":execution["activity_class"],
            "activity_execution_id":execution["id"],"activity_status":execution["status"]});
        Self::extend_attempts(&mut view, &attempts);
        for (key, value) in [("task_queue", &host["queue"]), ("business_key", &host["business_key"]), ("status", &host["status"]),
            ("closed_reason", &host["closed_reason"]), ("started_at", &host["started_at"]), ("closed_at", &host["closed_at"]),
            ("last_progress_at", &host["last_progress_at"]), ("compatibility", &host["compatibility"]),
            ("payload_codec", &host["payload_codec"]), ("schedule_to_start_deadline_at", &execution["schedule_deadline_at"]),
            ("schedule_to_close_deadline_at", &execution["schedule_to_close_deadline_at"]),
            ("last_heartbeat_at", &execution["last_heartbeat_at"]), ("last_failure", &execution["last_failure"])] {
            view[key] = value.clone();
        }
        view["result"] = match execution["result"].as_str() {
            Some(result) if execution["status"] == "completed" => super::wire(result),
            _ => Value::Null,
        };
        Ok(view)
    }

    delegate!(message_stream_workflow_bound(workflow_id: &str) -> Result<bool>);
    delegate!(record_malformed_message(workflow_id: &str, stream: &str, message_id: &Value) -> Result<()>);
    delegate!(message_stream_diagnostics(workflow_id: &str, stream: Option<&str>) -> Result<Vec<Value>>);

    /// `MessageStreamController::append`: the stream name, the workflow in
    /// this namespace, the request rules and the payload envelope, in PHP's
    /// order. A refused request or payload counts as malformed input.
    pub(crate) async fn append_message(&self, workflow_id: &str, stream: &str, body: Value, context: Value) -> Result<(StatusCode, Value)> {
        super::message_streams::check_path_name(stream)?;
        if !self.message_stream_workflow_bound(workflow_id).await? {
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::NOT_FOUND,
                response: json!({"accepted":false,"workflow_id":workflow_id,"stream_name":stream,"outcome":"rejected","reason":"instance_not_found"}),
            });
        }
        // A read-only Waterline projection takes no messages, whatever the
        // body; the store checks again under its lock.
        if let Some(run_id) = self.projected_current_run(workflow_id).await? {
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::CONFLICT,
                response: super::v1_projection::read_only_append(workflow_id, &run_id, stream),
            });
        }
        let body = super::validation::request_fields(body.clone());
        let blob = match self.message_payload(&body).await {
            Ok(blob) => blob,
            Err(error) => {
                if matches!(&error, super::RuntimeError::Protocol { status, .. } | super::RuntimeError::Refused { status, .. } if *status == StatusCode::UNPROCESSABLE_ENTITY) {
                    self.record_malformed_message(workflow_id, stream, &body["message_id"]).await?;
                }
                return Err(error);
            }
        };
        let message_id = body["message_id"].as_str().unwrap_or_default().to_owned();
        let (codec, structural) = (self.signal_codec.clone(), self.structural);
        match &*self.storage {
            Storage::Sqlite(store) => store.append_message(workflow_id, stream, &message_id, "avro", &blob, &context, codec, structural).await,
            Storage::Postgres(store) => store.append_message(workflow_id, stream, &message_id, "avro", &blob, &context, codec, structural).await,
            Storage::MySql(store) => store.append_message(workflow_id, stream, &message_id, "avro", &blob, &context, codec, structural).await,
        }
    }

    /// The request rules, then `AvroPayloadEnvelopeResolver::resolve`: no
    /// input is an empty argument list, plain values are encoded, and an
    /// inline envelope keeps its exact bytes.
    async fn message_payload(&self, body: &Value) -> Result<String> {
        super::message_streams::check_append(body)?;
        if body.get("input").is_none_or(Value::is_null) {
            return super::queries::empty_arguments(self.signal_codec.clone()).await;
        }
        super::input_envelope::transport(body)?;
        if let Some(blob) = self.plain_arguments(body).await? {
            return Ok(blob);
        }
        if self.prepare_external(&body["input"]).await?.is_some() {
            // PHP keeps the reference and resolves it for workers; native
            // does not resolve stream payload references yet.
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::NOT_IMPLEMENTED,
                response: json!({"accepted":false,"workflow_id":null,"message_id":body["message_id"],"outcome":"rejected",
                    "reason":"message_stream_external_payload_unavailable"}),
            });
        }
        self.decodable(&body["input"]["blob"], false).await?;
        super::envelope(body, "input")
    }

    /// `MessageStreamController::index` and `show`.
    pub(crate) async fn message_streams(&self, workflow_id: &str, stream: Option<&str>) -> Result<Value> {
        if let Some(stream) = stream {
            super::message_streams::check_path_name(stream)?;
        }
        if !self.message_stream_workflow_bound(workflow_id).await? {
            return Err(super::RuntimeError::Protocol {
                status: StatusCode::NOT_FOUND,
                response: json!({"message":"Workflow not found.","reason":"instance_not_found"}),
            });
        }
        let streams = self.message_stream_diagnostics(workflow_id, stream).await?;
        match stream {
            None => Ok(json!({"workflow_id":workflow_id,"count":streams.len(),"streams":streams})),
            Some(stream) => match streams.into_iter().next() {
                Some(found) => Ok(json!({"workflow_id":workflow_id,"stream":found})),
                None => Err(super::RuntimeError::Protocol {
                    status: StatusCode::NOT_FOUND,
                    response: json!({"workflow_id":workflow_id,"stream_name":stream,"reason":"message_stream_not_found"}),
                }),
            },
        }
    }

    /// `ActivityController::index`.
    pub(crate) async fn standalone_activities(&self, query: std::collections::BTreeMap<String, String>) -> Result<Value> {
        let request = super::standalone_activities::list_request(&query)?;
        let (page, more) = match &*self.storage {
            Storage::Sqlite(store) => store.standalone_hosts(&request).await?,
            Storage::Postgres(store) => store.standalone_hosts(&request).await?,
            Storage::MySql(store) => store.standalone_hosts(&request).await?,
        };
        let mut activities = Vec::with_capacity(page.len());
        for (host, execution) in &page {
            let attempts = self.standalone_attempts(host, execution).await?;
            let mut entry = json!({"activity_id":host["workflow_instance_id"],"workflow_id":host["workflow_instance_id"],
                "workflow_run_id":host["id"],"activity_execution_id":execution["id"],"activity_type":execution["activity_type"],
                "activity_class":execution["activity_class"],"activity_status":execution["status"]});
            Self::extend_attempts(&mut entry, &attempts);
            for (key, value) in [("task_queue", &host["queue"]), ("status", &host["status"]),
                ("status_bucket", &host["status_bucket"]), ("business_key", &host["business_key"]),
                ("started_at", &host["started_at"]), ("closed_at", &host["closed_at"])] {
                entry[key] = value.clone();
            }
            activities.push(entry);
        }
        Ok(json!({"activity_count":activities.len(),"activities":activities,
            "next_page_token":more.then(|| super::standalone_activities::page_token(request.offset + request.page_size))}))
    }

    /// The host run's activity view, as `RunActivityView` reads it.
    async fn standalone_attempts(&self, host: &Value, execution: &Value) -> Result<Value> {
        let activities = if execution.is_null() {
            json!([])
        } else {
            let workflow_id = host["workflow_instance_id"].as_str().unwrap_or_default();
            let run_id = host["id"].as_str().unwrap_or_default();
            self.activities(workflow_id, run_id, &super::activity_metadata_read::ActivityPage::first()).await?["activities"].clone()
        };
        Ok(super::standalone_activities::attempt_fields(execution, &activities))
    }

    fn extend_attempts(view: &mut Value, attempts: &Value) {
        for key in ["attempt_count", "current_attempt_id", "current_attempt_status", "current_attempt", "attempts"] {
            view[key] = attempts[key].clone();
        }
        view["attempt_state"] = json!({"activity_execution_id":attempts["activity_execution_id"],
            "attempt_count":attempts["attempt_count"],"current_attempt_id":attempts["current_attempt_id"],
            "current_attempt_status":attempts["current_attempt_status"],"attempts":attempts["attempts"]});
    }

    /// A schedule's plain `action.input`, encoded as a start's is.
    pub(crate) async fn encode_schedule_input(&self, body: &mut Value) -> Result<()> {
        if body["action"].get("input").is_some_and(|input| !input.is_null())
            && let Some(blob) = self.plain_arguments(&body["action"]).await?
        {
            body["action"]["input"] = json!({"codec":"avro","blob":blob});
        }
        Ok(())
    }

    pub(crate) async fn create_schedule(
        &self,
        mut body: Value,
        schedule_id: String,
        created: Value,
        paused: Value,
    ) -> Result<Value> {
        self.encode_schedule_input(&mut body).await?;
        let mut definition = super::schedules::definition(&body)?;
        definition.schedule_id = Some(schedule_id);
        if definition.action.get("input").is_some_and(|input| !input.is_null()) {
            let arguments = super::envelope(&definition.action, "input")?;
            if !self.check_protected_payload(&arguments).await? {
                super::queries::decode(
                    self.signal_codec.clone(), arguments, true, "invalid_schedule_arguments",
                ).await?;
            }
        }
        match &*self.storage {
            Storage::Sqlite(store) => store.create_schedule(definition, created, paused).await,
            Storage::Postgres(store) => store.create_schedule(definition, created, paused).await,
            Storage::MySql(store) => store.create_schedule(definition, created, paused).await,
        }
    }
    delegate!(describe_schedule(schedule: &str) -> Result<Value>);
    delegate!(activity_result(workflow_id: &str, run_id: &str, activity_id: &str) -> Result<Value>);
    delegate!(
        run_observation(
            workflow_id: &str,
            run_id: Option<&str>,
            options: &super::run_observation::Options,
            key: &str,
        ) -> Result<Value>
    );
    delegate!(schedule_history(schedule: &str, after: i64, limit: i64) -> Result<Value>);
    delegate!(edit_schedule(schedule: &str, operation: &str, note: Option<String>, context: Value) -> Result<Value>);
    delegate!(trigger_schedule(schedule: &str, overlap: Option<String>, context: Value) -> Result<Value>);
    pub(crate) async fn update_schedule(
        &self, schedule: &str, changes: super::schedules::Changes, context: Value,
    ) -> Result<Value> {
        if let Some(action) = changes.action.as_ref()
            && let Some(blob) = action["input"]["blob"].as_str()
        {
            self.check_protected_payload(blob).await?;
        }
        match &*self.storage {
            Storage::Sqlite(store) => store.update_schedule(schedule, changes, context).await,
            Storage::Postgres(store) => store.update_schedule(schedule, changes, context).await,
            Storage::MySql(store) => store.update_schedule(schedule, changes, context).await,
        }
    }
    delegate!(list_schedules(raw: Option<&str>, secret: &str) -> Result<Value>);
    delegate!(backfill_schedule(schedule: &str, range: super::schedule_backfill::Range, context: Value) -> Result<Value>);
    #[cfg(test)]
    pub(crate) async fn signal(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        name: &str,
        body: Value,
        context: Option<Value>,
    ) -> Result<Value> {
        self.signal_with_trace(workflow_id, run_id, name, body, context, None).await
    }

    pub(super) async fn signal_with_trace(
        &self, workflow_id: &str, run_id: Option<&str>, name: &str, body: Value,
        context: Option<Value>, trace_parent: Option<&str>,
    ) -> Result<Value> {
        self.signal_command(workflow_id, run_id, name, body, context, None, trace_parent).await
    }
    /// A bridge adapter's signal, recorded under its bridge identity. A
    /// command already recorded under it is answered as
    /// `deduped_existing_command`.
    pub(crate) async fn bridge_signal(&self, workflow_id: &str, name: &str, body: Value, context: Value,
        key: &super::bridge_adapters::BridgeKey<'_>) -> Result<Value> {
        self.signal_command(workflow_id, None, name, body, Some(context), Some(key), None).await
    }
    async fn signal_command(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        name: &str,
        body: Value,
        context: Option<Value>,
        bridge: Option<&super::bridge_adapters::BridgeKey<'_>>,
        trace_parent: Option<&str>,
    ) -> Result<Value> {
        let (body, prepared, mut external) = self.prepare_signal(name, body, bridge.is_none()).await?;
        if let Some(payload) = &mut external {
            payload.release_snapshot();
        }
        match &*self.storage {
            Storage::Sqlite(store) => {
                store
                    .signal(
                        workflow_id,
                        run_id,
                        name,
                        body,
                        prepared,
                        self.transition_codec.clone(),
                        context,
                        self.structural,
                        external.as_ref(),
                        bridge,
                        trace_parent,
                    )
                    .await
            }
            Storage::Postgres(store) => {
                store
                    .signal(
                        workflow_id,
                        run_id,
                        name,
                        body,
                        prepared,
                        self.transition_codec.clone(),
                        context,
                        self.structural,
                        external.as_ref(),
                        bridge,
                        trace_parent,
                    )
                    .await
            }
            Storage::MySql(store) => {
                store
                    .signal(
                        workflow_id,
                        run_id,
                        name,
                        body,
                        prepared,
                        self.transition_codec.clone(),
                        context,
                        self.structural,
                        external.as_ref(),
                        bridge,
                        trace_parent,
                    )
                    .await
            }
        }
    }
    /// A signal request validated and its arguments prepared, as the signal
    /// route prepares them before storage.
    async fn prepare_signal(
        &self,
        name: &str,
        body: Value,
        allow_protected: bool,
    ) -> Result<(Value, super::signal_payloads::PreparedSignal, Option<super::external_resolution::PreparedExternal>)> {
        use super::signal_payloads::PreparedSignal;
        let body = super::validation::request_fields(body);
        super::input_envelope::transport(&body)?;
        super::validation::operation_name(name, "signal")?;
        super::command_requests::signal(&body)?;
        // `AvroPayloadEnvelopeResolver::resolve` with the namespace's storage:
        // a runtime external reference is checked, then kept by reference.
        let mut external = if allow_protected {
            self.prepare_protected_boundary_external(&body["input"]).await?
        } else {
            self.prepare_external(&body["input"]).await?
        };
        if let Some(payload) = &external && payload.protected {
            let prepared = PreparedSignal::Protected {
                arguments: payload.stored(),
                identity: payload.reference.sha256.clone(),
            };
            return Ok((body, prepared, external));
        }
        let arguments = match external.as_mut() {
            Some(prepared) => prepared.blob()?,
            None => self.command_arguments(&body).await?,
        };
        if allow_protected && external.is_none() && self.check_protected_payload(&arguments).await? {
            let identity = super::command_intent::payload_identity(&arguments);
            return Ok((body, PreparedSignal::Protected { arguments, identity }, None));
        }
        let mut prepared = super::store::prepare_control_arguments(
            self.signal_codec.clone(),
            name.to_owned(),
            arguments,
            "invalid_signal_arguments",
            true,
        )
        .await?;
        if let Some(external) = &external {
            prepared.keep(external.stored());
        }
        Ok((body, PreparedSignal::Plain(prepared), external))
    }

    /// `POST /api/workflows/{workflow_id}/signal-with-start/{signal_name}`
    /// (Server #1133, shared .github#222): starts or reuses the instance's
    /// run and admits one signal on it in one transaction. The start half is
    /// validated and prepared as a start, the signal half as a signal, both
    /// before storage. Intakes on several nodes serialize in storage like
    /// any other transition (`two_nodes_racing_one_new_instance_...`).
    pub(crate) async fn signal_with_start(
        &self,
        workflow_id: &str,
        name: &str,
        body: Value,
        context: Value,
    ) -> Result<(StatusCode, Value)> {
        let body = super::validation::request_fields(body);
        let intake = super::signal_with_start::Intake::split(workflow_id, &body)?;
        let (start, memo, mut start_external) = self.prepare_start(intake.start, false).await?;
        if let Some(payload) = &mut start_external {
            payload.release_snapshot();
        }
        let (signal, prepared, mut signal_external) = self.prepare_signal(name, intake.signal, true).await?;
        if let Some(payload) = &mut signal_external {
            payload.release_snapshot();
        }
        let request = super::signal_with_start::Request {
            workflow_id,
            name,
            start: &start,
            memo: &memo,
            start_external: start_external.as_ref(),
            signal: &signal,
            signal_external: signal_external.as_ref(),
            closed_run_policy: intake.closed_run_policy,
            context: &context,
        };
        let (codec, limits) = (self.transition_codec.clone(), self.structural);
        match &*self.storage {
            Storage::Sqlite(store) => store.signal_with_start(&request, &prepared, codec, limits).await,
            Storage::Postgres(store) => store.signal_with_start(&request, &prepared, codec, limits).await,
            Storage::MySql(store) => store.signal_with_start(&request, &prepared, codec, limits).await,
        }
    }

    pub(crate) async fn repair_workflow(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        body: Value,
        context: Value,
    ) -> Result<(StatusCode, Value)> {
        let codec = self.transition_codec.clone();
        match &*self.storage {
            Storage::Sqlite(store) => store.repair_workflow(workflow_id, run_id, body, context, codec).await,
            Storage::Postgres(store) => store.repair_workflow(workflow_id, run_id, body, context, codec).await,
            Storage::MySql(store) => store.repair_workflow(workflow_id, run_id, body, context, codec).await,
        }
    }

    delegate!(run_in_namespace(workflow_id: &str, run_id: &str) -> Result<bool>);
    delegate!(stream_run(workflow_id: &str, run_id: &str) -> Result<Option<bool>>);
    delegate!(list_workflow_streams(run_id: &str) -> Result<Vec<Value>>);
    delegate!(show_workflow_stream(run_id: &str, name: &str) -> Result<Option<Value>>);
    delegate!(append_workflow_stream(
        workflow_id: &str,
        run_id: &str,
        name: &str,
        items: Vec<super::workflow_streams::StreamItem>,
        max_pending: i64,
    ) -> Result<super::workflow_streams::Appended>);
    delegate!(read_workflow_stream(run_id: &str, name: &str, from: i64, max_items: i64)
        -> Result<Option<super::workflow_streams::Window>>);
    delegate!(close_workflow_stream(
        run_id: &str,
        name: &str,
        error_reason: Option<String>,
        retention_seconds: Option<i64>,
    ) -> Result<Option<Value>>);
    pub(crate) async fn run_diagnostics(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        include_payload: bool,
    ) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.run_diagnostics(workflow_id, run_id, include_payload, &self.queries).await,
            Storage::Postgres(store) => store.run_diagnostics(workflow_id, run_id, include_payload, &self.queries).await,
            Storage::MySql(store) => store.run_diagnostics(workflow_id, run_id, include_payload, &self.queries).await,
        }
    }
    pub(crate) async fn describe(&self, workflow_id: &str, run_id: Option<&str>) -> Result<Value> {
        let stale_after = self.queries.worker_stale_after_seconds;
        let description = match &*self.storage {
            Storage::Sqlite(store) => store.describe_with(workflow_id, run_id, Some(stale_after)).await?,
            Storage::Postgres(store) => store.describe_with(workflow_id, run_id, Some(stale_after)).await?,
            Storage::MySql(store) => store.describe_with(workflow_id, run_id, Some(stale_after)).await?,
        };
        super::previews::describe(self.signal_codec.clone(), description).await
    }
    pub(crate) async fn list_runs(&self, workflow: &str, page: &super::continuations::RunPage) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.list_runs(workflow, page).await,
            Storage::Postgres(store) => store.list_runs(workflow, page).await,
            Storage::MySql(store) => store.list_runs(workflow, page).await,
        }
    }
    pub(super) async fn list_workflows(
        &self,
        filter: super::visibility::VisibilityFilter,
    ) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.list_workflows(&filter).await,
            Storage::Postgres(store) => store.list_workflows(&filter).await,
            Storage::MySql(store) => store.list_workflows(&filter).await,
        }
    }
    pub(super) async fn version_usage(&self, filter: super::version_usage::Filter) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.version_usage(&filter, &self.token).await,
            Storage::Postgres(store) => store.version_usage(&filter, &self.token).await,
            Storage::MySql(store) => store.version_usage(&filter, &self.token).await,
        }
    }
    pub(crate) async fn update_workflow(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        name: &str,
        body: Value,
        context: Option<Value>,
        trace_parent: Option<&str>,
    ) -> Result<(StatusCode, Value)> {
        self.update_command(workflow_id, run_id, name, body, context, None, trace_parent).await
    }
    /// A retained update's receipt by id; it never admits an update (#1131).
    pub(crate) async fn read_update(&self, workflow_id: &str, run_id: Option<&str>, update_id: &str,
        query: &std::collections::HashMap<String, String>) -> Result<(StatusCode, Value)> {
        let codec = self.signal_codec.clone();
        match &*self.storage {
            Storage::Sqlite(store) => store.read_update(workflow_id, run_id, update_id, query, codec).await,
            Storage::Postgres(store) => store.read_update(workflow_id, run_id, update_id, query, codec).await,
            Storage::MySql(store) => store.read_update(workflow_id, run_id, update_id, query, codec).await,
        }
    }
    /// A bridge adapter's update, whose request id is its bridge identity.
    /// An accepted command already recorded under it is answered as
    /// `deduped_existing_command`.
    pub(crate) async fn bridge_update(&self, workflow_id: &str, name: &str, body: Value, context: Value,
        key: &super::bridge_adapters::BridgeKey<'_>) -> Result<(StatusCode, Value)> {
        self.update_command(workflow_id, None, name, body, Some(context), Some(key), None).await
    }
    async fn update_command(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        name: &str,
        body: Value,
        context: Option<Value>,
        bridge: Option<&super::bridge_adapters::BridgeKey<'_>>,
        trace_parent: Option<&str>,
    ) -> Result<(StatusCode, Value)> {
        let body = super::validation::request_fields(body);
        super::input_envelope::transport(&body)?;
        super::validation::operation_name(name, "update")?;
        super::command_requests::update(&body)?;
        let mut external = if bridge.is_none() {
            self.prepare_protected_boundary_external(&body["input"]).await?
        } else {
            self.prepare_external(&body["input"]).await?
        };
        let arguments = match external.as_mut() {
            Some(prepared) => prepared.blob()?,
            None => self.command_arguments(&body).await?,
        };
        let prepared = if bridge.is_none() && self.check_protected_payload(&arguments).await? {
            super::updates::PreparedUpdate::Protected {
                frame: arguments,
                stored: external.as_ref().map(|payload| payload.stored()),
            }
        } else {
            super::updates::PreparedUpdate::Plain(super::store::prepare_control_arguments(
                self.signal_codec.clone(), name.to_owned(), arguments, "invalid_update_arguments", true,
            ).await?)
        };
        // Validation and completion can wait for a worker that needs the
        // same transfer slot. The verified registry identity is sufficient
        // for the transaction to claim the original reference.
        let external = external.map(|payload| (payload.reference, payload.uri));
        match &*self.storage {
            Storage::Sqlite(store) => {
                store
                    .update_workflow(workflow_id, run_id, name, body, prepared, context, self.signal_codec.clone(), self.structural, external.as_ref(), bridge, trace_parent)
                    .await
            }
            Storage::Postgres(store) => {
                store
                    .update_workflow(workflow_id, run_id, name, body, prepared, context, self.signal_codec.clone(), self.structural, external.as_ref(), bridge, trace_parent)
                    .await
            }
            Storage::MySql(store) => {
                store
                    .update_workflow(workflow_id, run_id, name, body, prepared, context, self.signal_codec.clone(), self.structural, external.as_ref(), bridge, trace_parent)
                    .await
            }
        }
    }
    delegate!(query_target(workflow_id: &str, selected_run: Option<&str>) -> Result<()>);
    pub(crate) async fn query_workflow(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        name: &str,
        body: Value,
        command: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        let body = super::validation::request_fields(body);
        super::input_envelope::transport(&body)?;
        let invalid = |field: &'static str, message: &'static str| {
            let mut error = super::validation::invalid(field, message);
            if let super::RuntimeError::Protocol { response, .. } = &mut error {
                response["workflow_id"] = json!(workflow_id);
            }
            error
        };
        super::validation::operation_name(name, "query")?;
        self.query_target(workflow_id, run_id).await?;
        let input = body.get("input").filter(|value| !value.is_null());
        if input.is_some_and(|value| !value.is_object() && !value.is_array()) {
            return Err(invalid("input", "The input field must be a list or an object."));
        }
        // Like PHP's AvroPayloadEnvelopeResolver, plain values are encoded
        // as the query's arguments. A runtime external reference is claimed
        // for a plain query. A query copies only bounded, verified bytes into
        // its transient task. A protected upload keeps its staging expiry.
        let mut external = match input {
            Some(_) => self.prepare_protected_boundary_external(&body["input"]).await?,
            None => None,
        };
        let arguments = match (input, external.as_mut()) {
            (None, _) => super::queries::empty_arguments(self.signal_codec.clone()).await?,
            (Some(_), Some(prepared)) => prepared.blob()?,
            (Some(_), None) => self.command_arguments(&body).await?,
        };
        let protected = self.check_protected_payload(&arguments).await?;
        if let Some(prepared) = &external
            && !protected
        {
            match &*self.storage {
                Storage::Sqlite(store) => store.claim_external(prepared).await?,
                Storage::Postgres(store) => store.claim_external(prepared).await?,
                Storage::MySql(store) => store.claim_external(prepared).await?,
            }
        }
        // The worker may need this same transfer slot to load its replay
        // snapshot or upload the result while this request waits for it.
        drop(external);
        if arguments.len() > super::queries::ARGUMENT_BYTES {
            return Err(refuse(
                StatusCode::PAYLOAD_TOO_LARGE,
                "query_arguments_exceed_budget",
            ));
        }
        let values = if protected {
            super::queries::QueryArguments::Protected
        } else {
            // Only a declared contract needs the server's decoded arguments.
            super::queries::read_arguments(self.signal_codec.clone(), arguments.clone()).await?
        };
        match &*self.storage {
            Storage::Sqlite(store) => {
                store
                    .query_workflow(workflow_id, run_id, name, arguments, values, &self.queries, command.as_ref())
                    .await
            }
            Storage::Postgres(store) => {
                store
                    .query_workflow(workflow_id, run_id, name, arguments, values, &self.queries, command.as_ref())
                    .await
            }
            Storage::MySql(store) => {
                store
                    .query_workflow(workflow_id, run_id, name, arguments, values, &self.queries, command.as_ref())
                    .await
            }
        }
    }
    /// `pollUpdateValidationTasks`.
    pub(crate) async fn poll_update_validation(&self, body: Value, protocol: &str) -> Result<Value> {
        super::update_validation::poll_rules(&body)?;
        let timeout = match body.get("timeout_seconds") {
            None | Some(Value::Null) => self.worker_poll_wait(),
            Some(value) => value.as_i64().and_then(|value| u64::try_from(value).ok()).unwrap_or(0),
        };
        let request = PageRequest::read(&body, self.history_pages())?;
        let worker_id = super::text(&body, "worker_id")?;
        let task_queue = super::text(&body, "task_queue")?;
        let leased = match &*self.storage {
            Storage::Sqlite(store) => store.update_validation_poll(worker_id, task_queue, timeout, protocol).await?,
            Storage::Postgres(store) => store.update_validation_poll(worker_id, task_queue, timeout, protocol).await?,
            Storage::MySql(store) => store.update_validation_poll(worker_id, task_queue, timeout, protocol).await?,
        };
        let task = match leased {
            Some(claim) => Some(self.update_validation_task(&claim.task_id, claim.attempt, request, protocol).await?),
            None => None,
        };
        let status = if task.is_some() { "leased" } else { "empty" };
        Ok(json!({"task":task,"poll_status":status}))
    }
    /// `POST /worker/update-validation-tasks/{taskId}/approve` and `/reject`.
    pub(crate) async fn complete_update_validation(&self, task_id: &str, body: Value, reject: bool) -> Result<(StatusCode, Value)> {
        super::update_validation::completion_rules(&body, reject)?;
        let failure = reject.then(|| body["failure"].clone());
        match &*self.storage {
            Storage::Sqlite(store) => store.complete_update_validation(task_id, &body, failure.as_ref()).await,
            Storage::Postgres(store) => store.complete_update_validation(task_id, &body, failure.as_ref()).await,
            Storage::MySql(store) => store.complete_update_validation(task_id, &body, failure.as_ref()).await,
        }
    }
    /// `POST /worker/update-validation-tasks/{taskId}/history`.
    pub(crate) async fn update_validation_history(&self, task_id: &str, body: Value, protocol: &str) -> Result<(StatusCode, Value)> {
        let pages = self.history_pages();
        match &*self.storage {
            Storage::Sqlite(store) => store.update_validation_history(task_id, &body, pages, protocol).await,
            Storage::Postgres(store) => store.update_validation_history(task_id, &body, pages, protocol).await,
            Storage::MySql(store) => store.update_validation_history(task_id, &body, pages, protocol).await,
        }
    }
    /// `POST /worker/query-tasks/{taskId}/history`.
    pub(crate) async fn query_history(&self, task_id: &str, body: Value, protocol: &str) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.query_history(task_id, &body, &self.queries, protocol).await,
            Storage::Postgres(store) => store.query_history(task_id, &body, &self.queries, protocol).await,
            Storage::MySql(store) => store.query_history(task_id, &body, &self.queries, protocol).await,
        }
    }
    /// A leased validation task as a worker receives it.
    async fn update_validation_task(&self, task_id: &str, attempt: i64, request: PageRequest, protocol: &str) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.update_validation_payload(task_id, attempt, request, protocol).await,
            Storage::Postgres(store) => store.update_validation_payload(task_id, attempt, request, protocol).await,
            Storage::MySql(store) => store.update_validation_payload(task_id, attempt, request, protocol).await,
        }
    }
    pub(super) async fn project_trace_origin(&self, answer: &mut Value, registration: &str) {
        use super::observability_context::{self, WorkflowLease};

        let Some(lease) = WorkflowLease::from_answer(answer) else { return; };
        let lookup = async {
            match &*self.storage {
                Storage::Sqlite(store) => store.trace_parent_for_lease(&lease, registration).await,
                Storage::Postgres(store) => store.trace_parent_for_lease(&lease, registration).await,
                Storage::MySql(store) => store.trace_parent_for_lease(&lease, registration).await,
            }
        };
        // An optional observation cannot wait behind the poll or change its result.
        if let Ok(Ok(Some(parent))) = tokio::time::timeout(Duration::from_millis(100), lookup).await {
            answer["task"][observability_context::FIELD] = observability_context::envelope(&parent);
        }
    }

    async fn project_command_trace(&self, answer: &mut Value, registration: &str) {
        use super::observability_context::{self, WorkflowLease};
        let Some(lease) = WorkflowLease::from_answer(answer) else { return; };
        let lookup = async {
            match &*self.storage {
                Storage::Sqlite(store) => store.command_traces_for_lease(&lease, registration).await,
                Storage::Postgres(store) => store.command_traces_for_lease(&lease, registration).await,
                Storage::MySql(store) => store.command_traces_for_lease(&lease, registration).await,
            }
        };
        if let Ok(Ok(commands)) = tokio::time::timeout(Duration::from_millis(100), lookup).await
            && !commands.is_empty()
        {
            let links = observability_context::command_links(&lease, self.namespace(), &commands);
            answer["task"][observability_context::LINKS_FIELD] = links;
        }
    }

    /// `pollWorkflowTasks`: workflow tasks, validation tasks or both, as
    /// `task_kinds` asks. Every task names its kind.
    pub(crate) async fn poll_workflow_tasks(
        &self, body: Value, protocol_version: &str, trace_registration: Option<&str>,
    ) -> Result<Value> {
        let kinds = super::update_validation::task_kinds(&body);
        let pages = self.history_pages();
        let wait = self.worker_poll_wait();
        let mark = |answer: Value| -> Result<Value> {
            if self.workflow_turn_negotiation() && answer["task"]["workflow_task_turn"].is_object()
                && protocol_version.trim() != super::workflow_turns::PROTOCOL_VERSION
            {
                return Err(refuse(StatusCode::CONFLICT, "workflow_task_turns_required"));
            }
            Ok(super::carried_polls::workflow_answer(answer))
        };
        if kinds == ["workflow"] {
            let mut answer = self.poll_with_trace_registration(
                body, "workflow", protocol_version, pages, wait,
                super::avro_json_strict::PollGrants::trace(trace_registration),
            ).await.and_then(mark)?;
            if let Some(registration) = trace_registration {
                self.project_command_trace(&mut answer, registration).await;
            }
            return Ok(answer);
        }
        let timeout = match body.get("timeout_seconds") {
            None | Some(Value::Null) => wait,
            Some(value) => value.as_i64()
                .filter(|seconds| (0..=60).contains(seconds))
                .and_then(|seconds| u64::try_from(seconds).ok())
                .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_poll_timeout"))?,
        };
        let request = PageRequest::read(&body, pages)?;
        let kinds = &kinds;
        let leased = super::poll_liveness::poll(&self.storage, body, timeout, |body| async move {
            // A repeat waits only for the rest of the poll's time.
            let timeout = body["timeout_seconds"].as_u64().map_or(timeout, |left| left.min(timeout));
            match &*self.storage {
                Storage::Sqlite(store) => store.multiplexed_poll(&body, kinds, protocol_version, pages, timeout, wait).await,
                Storage::Postgres(store) => store.multiplexed_poll(&body, kinds, protocol_version, pages, timeout, wait).await,
                Storage::MySql(store) => store.multiplexed_poll(&body, kinds, protocol_version, pages, timeout, wait).await,
            }
        }).await?;
        match leased {
            super::update_validation::Leased::Workflow(answer) => mark(answer),
            super::update_validation::Leased::Validation(task_id, attempt) => {
                let task = self.update_validation_task(&task_id, attempt, request, protocol_version).await?;
                Ok(json!({"task":task,"poll_status":"leased","server_capabilities":super::store::capabilities_slot()}))
            }
        }
    }

    pub(crate) async fn poll_query(&self, body: Value, protocol: &str) -> Result<Value> {
        super::poll_liveness::poll(&self.storage, body, self.query_poll_wait(), |body| async move {
            match &*self.storage {
                Storage::Sqlite(store) => store.poll_query(body, &self.queries, protocol).await,
                Storage::Postgres(store) => store.poll_query(body, &self.queries, protocol).await,
                Storage::MySql(store) => store.poll_query(body, &self.queries, protocol).await,
            }
        }).await
    }

    pub(crate) async fn release_unsupported_query_patch(&self, task_id: &str, body: Value) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.release_unsupported_query_patch(task_id, &body, &self.queries).await,
            Storage::Postgres(store) => store.release_unsupported_query_patch(task_id, &body, &self.queries).await,
            Storage::MySql(store) => store.release_unsupported_query_patch(task_id, &body, &self.queries).await,
        }
    }
    pub(crate) async fn query_status(&self, id: &str, owner: &str, attempt: i64) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.query_status(id, owner, attempt, &self.queries).await,
            Storage::Postgres(store) => store.query_status(id, owner, attempt, &self.queries).await,
            Storage::MySql(store) => store.query_status(id, owner, attempt, &self.queries).await,
        }
    }
    pub(crate) async fn complete_query(&self, task_id: &str, body: Value) -> Result<Value> {
        // Check retained decisions and live authority before codec work, then
        // repeat the same fences atomically after decoding.
        let receipt = match &*self.storage {
            Storage::Sqlite(store) => {
                store
                    .guard_query_outcome(task_id, &body, false, &self.queries)
                    .await
            }
            Storage::Postgres(store) => {
                store
                    .guard_query_outcome(task_id, &body, false, &self.queries)
                    .await
            }
            Storage::MySql(store) => {
                store
                    .guard_query_outcome(task_id, &body, false, &self.queries)
                    .await
            }
        }?;
        if let Some(receipt) = receipt {
            return Ok(receipt);
        }
        // A plain `result` without an envelope needs no decoding.
        let plain_only = body.get("result").is_some_and(|value| !value.is_null())
            && body.get("result_envelope").is_none_or(Value::is_null);
        let mut protected_result = None;
        if !plain_only {
            let mut external = if body["result_envelope"].get("external_payload").is_some() {
                self.prepare_protected_boundary_external(&body["result_envelope"]).await?
            } else {
                None
            };
            let result = match &mut external {
                Some(prepared) if prepared.protected => prepared.blob()?,
                _ => super::envelope(&body, "result_envelope")?,
            };
            if result.len() > super::payload_limits::RESULT_BYTES {
                return Err(refuse(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "query_result_exceeds_budget",
                ));
            }
            if self.check_protected_payload(&result).await? {
                if body.get("result").is_some_and(|value| !value.is_null()) {
                    return Err(refuse(StatusCode::UNPROCESSABLE_ENTITY, "payload_plaintext_projection_forbidden"));
                }
                protected_result = Some(result);
            } else {
                super::queries::decode(self.signal_codec.clone(), result, false, "invalid_query_result").await?;
            }
        }
        self.record_query_outcome(task_id, body, false, protected_result.as_deref()).await
    }
    pub(crate) async fn finish_query(
        &self,
        task_id: &str,
        body: Value,
        failed: bool,
    ) -> Result<Value> {
        self.record_query_outcome(task_id, body, failed, None).await
    }

    async fn record_query_outcome(
        &self,
        task_id: &str,
        body: Value,
        failed: bool,
        protected_result: Option<&str>,
    ) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => {
                store
                    .finish_query(task_id, body, failed, &self.queries, protected_result)
                    .await
            }
            Storage::Postgres(store) => {
                store
                    .finish_query(task_id, body, failed, &self.queries, protected_result)
                    .await
            }
            Storage::MySql(store) => {
                store
                    .finish_query(task_id, body, failed, &self.queries, protected_result)
                    .await
            }
        }
    }
    delegate!(
        activity_metadata_input(
            workflow_id: &str,
            run_id: &str,
            page: &super::activity_metadata_read::ActivityPage,
        ) -> Result<super::activity_metadata_read::ActivityPageInput>
    );
    /// `HistoryController::export`: one run's replay bundle.
    pub(crate) async fn history_export(&self, workflow_id: &str, run_id: &str, schema: Option<&str>, revision: Option<&str>) -> Result<Value> {
        let format = super::history_export::Format::requested(schema, revision)?;
        let bundle = self.history_bundle(workflow_id, run_id, format).await?;
        // server#1477: a retained cause chain leaves only inside the portable
        // envelope, which bundle readers refuse; a bundle request is refused
        // whole rather than stripped.
        if format != super::history_export::Format::Portable
            && bundle["history_events"].as_array().is_some_and(|events| super::failure_causes::events_require_reader(events))
        {
            return Err(refuse(StatusCode::CONFLICT, super::failure_causes::ENVELOPE_REQUIRED));
        }
        Ok(bundle)
    }
    /// One run's replay bundle, signed when configured.
    async fn history_bundle(&self, workflow_id: &str, run_id: &str, format: super::history_export::Format) -> Result<Value> {
        use super::history_export::Format;
        let revision = match format {
            Format::Bundle(revision) => Some(revision),
            Format::Portable => None,
        };
        let (mut rows, memo) = match &*self.storage {
            Storage::Sqlite(store) => store.history_export_rows(workflow_id, run_id, revision).await?,
            Storage::Postgres(store) => store.history_export_rows(workflow_id, run_id, revision).await?,
            Storage::MySql(store) => store.history_export_rows(workflow_id, run_id, revision).await?,
        };
        (rows.memo, rows.memo_payload) = super::memos::export(self.signal_codec.clone(), memo).await?;
        let signing = crate::settings::text("DW_V2_HISTORY_EXPORT_SIGNING_KEY").map(|key| {
            super::history_export::Signing { key, key_id: crate::settings::text("DW_V2_HISTORY_EXPORT_SIGNING_KEY_ID") }
        });
        let exported_at = super::task_queues::json_time(Some(super::store::now()));
        let exported_at = exported_at.as_str().unwrap_or_default().to_owned();
        // Decoding payload frames and hashing the bundle stay off the async workers.
        tokio::task::spawn_blocking(move || match format {
            Format::Bundle(_) => super::history_export::bundle(&rows, &exported_at, signing.as_ref()),
            Format::Portable => super::history_export::portable(super::history_export::bundle(&rows, &exported_at, None), signing.as_ref()),
        })
            .await
            .map_err(|_| refuse(StatusCode::SERVICE_UNAVAILABLE, "history_export_unavailable"))
    }
    /// One page of a run's activity metadata (Server #1691).
    pub(crate) async fn activities(
        &self,
        workflow_id: &str,
        run_id: &str,
        page: &super::activity_metadata_read::ActivityPage,
    ) -> Result<Value> {
        // Finish every read before taking the codec permit, so a listing never
        // holds codec capacity while it waits on the database.
        let input = self.activity_metadata_input(workflow_id, run_id, page).await?;
        let permit = self
            .signal_codec
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
                refuse(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "activity_metadata_unavailable",
                )
            })?;
        let workflow_id = workflow_id.to_owned();
        let run_id = run_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut activities = super::activity_metadata::project(&input.events, &input.executions);
            // An attempt event can name another activity than its snapshot;
            // only the page's activities are listed.
            if let Some(listed) = activities.as_array_mut() {
                listed.retain(|activity| activity["id"].as_str().is_some_and(|id| input.ids.contains(id)));
            }
            let next_page_token = input.next.as_ref().map(super::activity_metadata_read::ActivityPage::token);
            json!({"workflow_id":workflow_id,"run_id":run_id,"activities":activities,"next_page_token":next_page_token})
        })
        .await
        .map_err(|_| {
            refuse(
                StatusCode::SERVICE_UNAVAILABLE,
                "activity_metadata_unavailable",
            )
        })
    }
    delegate!(
        history(
            workflow_id: &str,
            run_id: &str,
            after_sequence: i64,
            page_size: i64,
            wait_seconds: u64,
        ) -> Result<Value>
    );
    pub(crate) async fn register(&self, body: Value) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.register(body, &self.queries).await,
            Storage::Postgres(store) => store.register(body, &self.queries).await,
            Storage::MySql(store) => store.register(body, &self.queries).await,
        }
    }
    pub(crate) async fn worker_heartbeat(&self, body: Value) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.worker_heartbeat(body, &self.queries).await,
            Storage::Postgres(store) => store.worker_heartbeat(body, &self.queries).await,
            Storage::MySql(store) => store.worker_heartbeat(body, &self.queries).await,
        }
    }
    pub(crate) async fn list_workers(
        &self,
        filter: &super::worker_management::WorkerListFilter<'_>,
    ) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.list_workers(filter, &self.queries).await,
            Storage::Postgres(store) => store.list_workers(filter, &self.queries).await,
            Storage::MySql(store) => store.list_workers(filter, &self.queries).await,
        }
    }
    pub(crate) async fn list_task_queues(&self, page: &super::list_pages::Page) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.list_task_queues(&self.queries, page).await,
            Storage::Postgres(store) => store.list_task_queues(&self.queries, page).await,
            Storage::MySql(store) => store.list_task_queues(&self.queries, page).await,
        }
    }
    pub(crate) async fn describe_task_queue(&self, queue: &str) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.describe_task_queue(queue, &self.queries).await,
            Storage::Postgres(store) => store.describe_task_queue(queue, &self.queries).await,
            Storage::MySql(store) => store.describe_task_queue(queue, &self.queries).await,
        }
    }
    pub(crate) async fn build_id_action(&self, queue: &str, body: Value, action: super::deployments::Action) -> Result<(StatusCode, Value)> {
        match &*self.storage {
            Storage::Sqlite(store) => store.build_id_action(queue, &body, action).await,
            Storage::Postgres(store) => store.build_id_action(queue, &body, action).await,
            Storage::MySql(store) => store.build_id_action(queue, &body, action).await,
        }
    }
    /// Server #577: a queue's activity dispatch state.
    pub(crate) async fn activity_dispatch(&self, queue: &str) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.activity_dispatch(queue).await,
            Storage::Postgres(store) => store.activity_dispatch(queue).await,
            Storage::MySql(store) => store.activity_dispatch(queue).await,
        }
    }
    pub(crate) async fn pause_activity_dispatch(&self, queue: &str, body: &Value, paused_by: Option<Value>) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.pause_activity_dispatch(queue, body, paused_by).await,
            Storage::Postgres(store) => store.pause_activity_dispatch(queue, body, paused_by).await,
            Storage::MySql(store) => store.pause_activity_dispatch(queue, body, paused_by).await,
        }
    }
    pub(crate) async fn resume_activity_dispatch(&self, queue: &str, resumed_by: Option<Value>) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.resume_activity_dispatch(queue, resumed_by).await,
            Storage::Postgres(store) => store.resume_activity_dispatch(queue, resumed_by).await,
            Storage::MySql(store) => store.resume_activity_dispatch(queue, resumed_by).await,
        }
    }
    pub(crate) async fn priority_fairness(&self, queue: &str) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.priority_fairness(queue).await,
            Storage::Postgres(store) => store.priority_fairness(queue).await,
            Storage::MySql(store) => store.priority_fairness(queue).await,
        }
    }
    pub(crate) async fn deployments(&self) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.deployments().await,
            Storage::Postgres(store) => store.deployments().await,
            Storage::MySql(store) => store.deployments().await,
        }
    }
    pub(crate) async fn deployment(&self, name: &str) -> Result<(StatusCode, Value)> {
        match &*self.storage {
            Storage::Sqlite(store) => store.deployment(name).await,
            Storage::Postgres(store) => store.deployment(name).await,
            Storage::MySql(store) => store.deployment(name).await,
        }
    }
    pub(crate) async fn deployment_action(&self, name: &str, action: super::deployments::Action) -> Result<(StatusCode, Value)> {
        match &*self.storage {
            Storage::Sqlite(store) => store.deployment_action(name, action).await,
            Storage::Postgres(store) => store.deployment_action(name, action).await,
            Storage::MySql(store) => store.deployment_action(name, action).await,
        }
    }
    /// Server #519: a read-only retirement inventory.
    pub(crate) async fn retirement(&self, queue: &str, target: super::retirement::Target) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.retirement(queue, target).await,
            Storage::Postgres(store) => store.retirement(queue, target).await,
            Storage::MySql(store) => store.retirement(queue, target).await,
        }
    }
    /// Server #519: guarded retirement.
    pub(crate) async fn retire(&self, queue: &str, target: super::retirement::Target, body: Value, retired_by: Option<Value>) -> Result<(StatusCode, Value)> {
        match &*self.storage {
            Storage::Sqlite(store) => store.retire(queue, target, &body, retired_by).await,
            Storage::Postgres(store) => store.retire(queue, target, &body, retired_by).await,
            Storage::MySql(store) => store.retire(queue, target, &body, retired_by).await,
        }
    }
    pub(crate) async fn deployment_retirement(&self, name: &str) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.deployment_retirement(name).await,
            Storage::Postgres(store) => store.deployment_retirement(name).await,
            Storage::MySql(store) => store.deployment_retirement(name).await,
        }
    }
    pub(crate) async fn deployment_retire(&self, name: &str, body: Value, retired_by: Option<Value>) -> Result<(StatusCode, Value)> {
        match &*self.storage {
            Storage::Sqlite(store) => store.deployment_retire(name, &body, retired_by).await,
            Storage::Postgres(store) => store.deployment_retire(name, &body, retired_by).await,
            Storage::MySql(store) => store.deployment_retire(name, &body, retired_by).await,
        }
    }
    pub(crate) async fn task_queue_build_ids(&self, queue: &str) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.task_queue_build_ids(queue, &self.queries).await,
            Storage::Postgres(store) => store.task_queue_build_ids(queue, &self.queries).await,
            Storage::MySql(store) => store.task_queue_build_ids(queue, &self.queries).await,
        }
    }
    pub(crate) async fn describe_worker(&self, worker_id: &str) -> Result<Value> {
        match &*self.storage {
            Storage::Sqlite(store) => store.describe_worker(worker_id, &self.queries).await,
            Storage::Postgres(store) => store.describe_worker(worker_id, &self.queries).await,
            Storage::MySql(store) => store.describe_worker(worker_id, &self.queries).await,
        }
    }
    delegate!(remove_worker(worker_id: &str) -> Result<Value>);
    pub(crate) async fn deregister_fenced(&self, worker_id: &str, body: Value) -> Result<Value> {
        let codec = self.transition_codec.clone();
        match &*self.storage {
            Storage::Sqlite(store) => store.deregister_fenced(worker_id, body, codec).await,
            Storage::Postgres(store) => store.deregister_fenced(worker_id, body, codec).await,
            Storage::MySql(store) => store.deregister_fenced(worker_id, body, codec).await,
        }
    }
    #[cfg(test)]
    delegate!(poll(body: Value, kind: &'static str, protocol_version: &str) -> Result<Value>);
    pub(crate) async fn poll_with_trace_registration(
        &self, body: Value, kind: &'static str, protocol_version: &str, pages: super::history_pages::HistoryPages,
        default_wait: u64, grants: super::avro_json_strict::PollGrants<'_>,
    ) -> Result<Value> {
        super::poll_liveness::poll(&self.storage, body, default_wait, |body| async move {
            match &*self.storage {
                Storage::Sqlite(store) => store.poll_with_trace_registration(body, kind, protocol_version, pages, default_wait, grants).await,
                Storage::Postgres(store) => store.poll_with_trace_registration(body, kind, protocol_version, pages, default_wait, grants).await,
                Storage::MySql(store) => store.poll_with_trace_registration(body, kind, protocol_version, pages, default_wait, grants).await,
            }
        }).await
    }
    delegate!(decline_strict_activity_delivery(task: &Value, token: &str, poll_request_id: Option<&str>, mark: Option<(&'static str, Value)>) -> Result<()>);
    delegate!(strict_marks(run_id: Option<&str>, queue: Option<&str>) -> Result<Vec<(String, Value)>>);
    delegate!(strict_workflow_registration(worker_id: &str) -> Result<Option<super::avro_json_strict_workflow::Registration>>);
    delegate!(release_strict_workflow_task(task_id: &str, owner: &str, attempt: i64, decline: super::avro_json_strict::Decline) -> Result<bool>);
    delegate!(release_strict_validation(task_id: &str, owner: &str, attempt: i64) -> Result<bool>);
    delegate!(release_strict_query(task_id: &str, owner: &str, attempt: i64) -> Result<bool>);
    delegate!(strict_workflow_marks(run_id: Option<&str>, queue: Option<&str>) -> Result<Vec<(String, Value)>>);
    delegate!(create_worker_session(body: Value) -> Result<super::worker_sessions::Answer>);
    delegate!(heartbeat_worker_session(session_id: &str, body: Value) -> Result<super::worker_sessions::Answer>);
    delegate!(close_worker_session(session_id: &str, body: Value) -> Result<super::worker_sessions::Answer>);
    delegate!(list_worker_sessions() -> Result<Value>);
    delegate!(show_worker_session(session_id: &str) -> Result<Value>);
    delegate!(heartbeat_task(task_id: &str, body: Value) -> Result<Value>);
    pub(crate) async fn deliver_cancellation(&self, task_id: &str, body: Value) -> Result<Value> {
        let codec = self.transition_codec.clone();
        match &*self.storage {
            Storage::Sqlite(store) => store.deliver_cancellation(task_id, body, codec).await,
            Storage::Postgres(store) => store.deliver_cancellation(task_id, body, codec).await,
            Storage::MySql(store) => store.deliver_cancellation(task_id, body, codec).await,
        }
    }
    delegate!(task_history(task_id: &str, body: Value, pages: super::history_pages::HistoryPages, protocol: &str) -> Result<Value>);
    delegate!(release_unsupported_workflow_patch(task_id: &str, body: Value) -> Result<Value>);
    delegate!(release_unsupported_sdk_behavior_flag(task_id: &str, body: Value) -> Result<Value>);
    delegate!(fail_workflow_task(task_id: &str, body: Value) -> Result<Value>);
    pub(crate) async fn complete_workflow(
        &self,
        task_id: &str,
        body: Value,
        worker: Option<super::runtime_credentials::Principal>,
        protocol: Option<&str>,
    ) -> Result<Value> {
        self.complete_or_checkpoint(task_id, body, worker, protocol, None).await
    }

    /// After the refusal of a completion or a checkpoint: its finished local
    /// activities are recorded, and the task goes back into its queue. If there
    /// are none and no repeat can make the request valid, its run is marked as
    /// blocked (.github#989). The worker gets the refusal in any case, so a
    /// fault here changes only that the task comes again as before.
    pub(crate) async fn completion_refused(&self, task_id: &str, sent: Value, worker: Option<super::runtime_credentials::Principal>,
        protocol: Option<&str>, error: &super::RuntimeError)
    {
        let Some(reason) = super::refused_commands::answered(error) else { return };
        let refusal = super::refused_commands::permanent(error);
        let checkpoint = super::scope_checkpoint::Checkpoint::finished(refusal.as_ref().map_or(reason, |refusal| &refusal.text), &sent);
        let mut commands = sent["commands"].as_array().cloned().unwrap_or_default();
        let mut limit = refusal.as_ref().and_then(|refusal| refusal.index).unwrap_or(commands.len());
        // A refusal that doesn't say its command stands behind the commands
        // that are accepted without it, so shorter parts are tried.
        for _ in 0..REFUSED_PARTS {
            commands.truncate(limit);
            commands.truncate(super::refused_commands::finished(&commands));
            if commands.is_empty() {
                break;
            }
            let mut part = sent.clone();
            part["commands"] = Value::Array(commands.clone());
            let kept = match super::completion_rules::checked(part, protocol) {
                Ok(part) => Box::pin(self.complete_or_checkpoint(task_id, part, worker.clone(), protocol, Some(&checkpoint))).await,
                Err(error) => Err(error),
            };
            match kept {
                Ok(answer) if answer["checkpointed"] == true => return,
                Err(error) if super::refused_commands::answered(&error).is_none() => break,
                refused => limit = refused.err().and_then(|error| super::refused_commands::permanent(&error)?.index)
                    .unwrap_or(usize::MAX).min(commands.len() - 1),
            }
        }
        let Some(refusal) = refusal else { return };
        let marked = match &*self.storage {
            Storage::Sqlite(store) => store.block_refused_completion(task_id, sent, &refusal.text).await,
            Storage::Postgres(store) => store.block_refused_completion(task_id, sent, &refusal.text).await,
            Storage::MySql(store) => store.block_refused_completion(task_id, sent, &refusal.text).await,
        };
        if let Err(error) = marked && error.storage_diagnostic().is_some() {
            eprintln!("{}", json!({"event": "refused_completion_not_marked", "task_id": task_id, "error": error.bounded()}));
        }
    }

    /// POST …/cancellation-scopes/checkpoint, after its route checks: the
    /// completion's payload preparation, then the store's checkpoint.
    pub(crate) async fn checkpoint_cancellation_scope(
        &self,
        task_id: &str,
        body: Value,
        worker: Option<super::runtime_credentials::Principal>,
        protocol: Option<&str>,
        checkpoint: &super::scope_checkpoint::Checkpoint,
    ) -> Result<Value> {
        self.complete_or_checkpoint(task_id, body, worker, protocol, Some(checkpoint)).await
    }

    async fn complete_or_checkpoint(
        &self,
        task_id: &str,
        body: Value,
        worker: Option<super::runtime_credentials::Principal>,
        protocol: Option<&str>,
        checkpoint: Option<&super::scope_checkpoint::Checkpoint>,
    ) -> Result<Value> {
        // A task the namespace does not hold is answered before any payload
        // is read or fetched, as PHP's guards run before its normalizer.
        let held = match &*self.storage {
            Storage::Sqlite(store) => store.task_held(task_id).await?,
            Storage::Postgres(store) => store.task_held(task_id).await?,
            Storage::MySql(store) => store.task_held(task_id).await?,
        };
        if !held {
            return Err(refuse(StatusCode::NOT_FOUND, "task_not_found"));
        }
        // Server #1824: a body refusal is answered with the ownership guard's
        // refusal when the claim is stale, as PHP guards before it reads
        // commands. The transport rules (`completion_rules`) ran earlier, as
        // they do in PHP, so the claim's own fields are well formed.
        let claim = json!({"lease_owner": body["lease_owner"], "workflow_task_attempt": body["workflow_task_attempt"],
            "registration_token": body["registration_token"]});
        // Server #1746: a completion that admitted service calls runs their
        // deferred handlers after it commits. Only such a completion pays
        // for the lookup.
        let authored_calls = body["commands"].as_array()
            .is_some_and(|commands| commands.iter().any(|command| command["type"] == super::service_calls::authored::COMMAND));
        let completed = Box::pin(self.complete_or_checkpoint_checked(task_id, body, worker, protocol, checkpoint)).await;
        if authored_calls
            && let Ok(answer) = &completed
            && answer["recorded"] == true
            && let Some(run) = answer["run_id"].as_str()
        {
            self.spawn_service_call_dispatches(run.to_owned());
        }
        match completed {
            Err(error) if super::workflow_task_guard::body_refusal(&error) => {
                let stale = match &*self.storage {
                    Storage::Sqlite(store) => store.stale_claim_refusal(task_id, &claim).await,
                    Storage::Postgres(store) => store.stale_claim_refusal(task_id, &claim).await,
                    Storage::MySql(store) => store.stale_claim_refusal(task_id, &claim).await,
                };
                Err(stale.ok().flatten().unwrap_or(error))
            }
            other => other,
        }
    }

    /// Checks the payloads of a request's commands, verifies every reference
    /// among them and decodes what the store compares, before the transaction.
    async fn prepare_commands(
        &self, body: Value, worker: Option<&super::runtime_credentials::Principal>,
    ) -> Result<(Value, super::external_resolution::PreparedCommands)> {
        self.check_command_payloads(&body).await?;
        // Service-call requests stored by reference release their transfer
        // slot before the command references take it (Server #1746).
        let service_requests = self.prepare_service_requests(&body, worker).await?;
        let commands = body["commands"].as_array()
            .filter(|commands| !commands.is_empty() || super::sdk_behavior_flags::has_additions(&body))
            .ok_or_else(|| refuse(StatusCode::UNPROCESSABLE_ENTITY, "invalid_commands"))?;
        let payloads = commands.iter().flat_map(super::command_payloads::by_reference).collect();
        let mut external = self.verify_references(payloads).await?;
        external.service_requests = service_requests;
        let body = super::completion_rules::canonical_payloads(body)?;
        for (index, command) in body["commands"].as_array().into_iter().flatten().enumerate() {
            if command["type"] == super::external_signals::COMMAND {
                let signal = super::external_signals::prepare(self.transition_codec.clone(), command, &mut external).await?;
                external.signals.insert(index, signal);
            }
        }
        Ok((body, external))
    }

    async fn complete_or_checkpoint_checked(
        &self,
        task_id: &str,
        body: Value,
        worker: Option<super::runtime_credentials::Principal>,
        protocol: Option<&str>,
        checkpoint: Option<&super::scope_checkpoint::Checkpoint>,
    ) -> Result<Value> {
        let (body, mut external) = self.prepare_commands(body, worker.as_ref()).await?;
        if let Some(commands) = body["commands"].as_array() {
            for command in commands
                .iter()
                .filter(|command| command["type"] == "continue_as_new")
            {
                if command
                    .get("arguments")
                    .is_some_and(|value| !value.is_null())
                {
                    let arguments = match external.get_mut(&command["arguments"]) {
                        Some(payload) if payload.protected => continue,
                        Some(payload) => payload.blob()?,
                        None => super::envelope(command, "arguments")?,
                    };
                    if !self.check_protected_payload(&arguments).await? {
                        super::queries::decode(
                            self.signal_codec.clone(), arguments, true, "invalid_continue_as_new_arguments",
                        ).await?;
                    }
                }
            }
            for command in commands
                .iter()
                .filter(|command| command["type"] == "complete_update")
            {
                // A verified reference, protected or not, was validated when
                // it was prepared; its size takes the inline result's budget
                // (Server #1802).
                if let Some(prepared) = external.get(&command["result"]) {
                    if prepared.reference.size_bytes > super::payload_limits::RESULT_BYTES as i64 {
                        return Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "update_result_exceeds_budget"));
                    }
                    continue;
                }
                let result = super::envelope(command, "result")?;
                if result.len() > super::payload_limits::RESULT_BYTES {
                    return Err(refuse(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "update_result_exceeds_budget",
                    ));
                }
                if !self.check_protected_payload(&result).await? {
                    super::queries::decode(self.signal_codec.clone(), result, false, "invalid_update_result").await?;
                }
            }
        }
        let polling = super::carried_polls::Config { protocol, pages: self.history_pages(), default_wait: self.worker_poll_wait() };
        match &*self.storage {
            Storage::Sqlite(store) => {
                store
                    .complete_or_checkpoint(task_id, body, self.transition_codec.clone(), external, worker, polling, self.structural, checkpoint)
                    .await
            }
            Storage::Postgres(store) => {
                store
                    .complete_or_checkpoint(task_id, body, self.transition_codec.clone(), external, worker, polling, self.structural, checkpoint)
                    .await
            }
            Storage::MySql(store) => {
                store
                    .complete_or_checkpoint(task_id, body, self.transition_codec.clone(), external, worker, polling, self.structural, checkpoint)
                    .await
                    .map_err(super::payload_limits::packet_refusal)
            }
        }
    }
    pub(crate) async fn close_workflow(
        &self,
        command: super::cancellation::TerminalCommand,
        workflow_id: &str,
        run_id: Option<&str>,
        body: Value,
        context: Option<Value>,
    ) -> Result<(StatusCode, Value)> {
        let (reason, blob) =
            super::cancellation::prepare_reason(&body, self.signal_codec.clone()).await?;
        match &*self.storage {
            Storage::Sqlite(store) => {
                store
                    .close_workflow(command, workflow_id, run_id, reason, blob, context)
                    .await
            }
            Storage::Postgres(store) => {
                store
                    .close_workflow(command, workflow_id, run_id, reason, blob, context)
                    .await
            }
            Storage::MySql(store) => {
                store
                    .close_workflow(command, workflow_id, run_id, reason, blob, context)
                    .await
            }
        }
    }
    /// `WorkflowController::redriveRun`: the run must exist before its
    /// request is validated.
    pub(crate) async fn redrive_run(&self, workflow_id: &str, run_id: &str, body: Value, context: Value) -> Result<(StatusCode, Value)> {
        if !self.run_in_namespace(workflow_id, run_id).await? {
            return Err(super::redrive::run_not_found(workflow_id, run_id));
        }
        let request_id = super::redrive::request_id(&body)?;
        match &*self.storage {
            Storage::Sqlite(store) => store.redrive_run(workflow_id, run_id, request_id, context).await,
            Storage::Postgres(store) => store.redrive_run(workflow_id, run_id, request_id, context).await,
            Storage::MySql(store) => store.redrive_run(workflow_id, run_id, request_id, context).await,
        }
    }
    /// `WorkflowStub::attemptArchive` for the current run.
    pub(crate) async fn archive_workflow(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        body: Value,
        context: Value,
    ) -> Result<(StatusCode, Value)> {
        let reason = super::archive::reason(&body, workflow_id)?;
        let blob = super::archive::payload(reason.as_deref())?;
        match &*self.storage {
            Storage::Sqlite(store) => store.archive_workflow(workflow_id, run_id, reason, blob, context).await,
            Storage::Postgres(store) => store.archive_workflow(workflow_id, run_id, reason, blob, context).await,
            Storage::MySql(store) => store.archive_workflow(workflow_id, run_id, reason, blob, context).await,
        }
    }
    pub(crate) async fn request_cancellation(
        &self,
        workflow_id: &str,
        run_id: Option<&str>,
        body: Value,
        context: Option<Value>,
        trace_parent: Option<&str>,
    ) -> Result<(StatusCode, Value)> {
        let (reason, budget) = super::cooperative::validate_request(&body)?;
        match &*self.storage {
            Storage::Sqlite(store) => {
                store
                    .request_cancellation(
                        workflow_id,
                        run_id,
                        reason,
                        budget,
                        self.transition_codec.clone(),
                        context,
                        trace_parent,
                    )
                    .await
            }
            Storage::Postgres(store) => {
                store
                    .request_cancellation(
                        workflow_id,
                        run_id,
                        reason,
                        budget,
                        self.transition_codec.clone(),
                        context,
                        trace_parent,
                    )
                    .await
            }
            Storage::MySql(store) => {
                store
                    .request_cancellation(
                        workflow_id,
                        run_id,
                        reason,
                        budget,
                        self.transition_codec.clone(),
                        context,
                        trace_parent,
                    )
                    .await
            }
        }
    }
    async fn prepare_activity_result(
        &self, body: &Value,
    ) -> Result<(String, Option<super::external_resolution::PreparedExternal>)> {
        let external = self.prepare_protected_boundary_external(&body["result"]).await?;
        let stored = match &external {
            Some(prepared) => prepared.stored(),
            None => {
                let blob = super::envelope(body, "result")?;
                if !self.check_protected_payload(&blob).await? {
                    super::validation::payload_levels("result", &body["result"])?;
                }
                blob
            }
        };
        Ok((stored, external))
    }

    pub(crate) async fn complete_activity(&self, task_id: &str, body: Value, protocol: &str) -> Result<Value> {
        self.complete_activity_continuing(task_id, body, protocol, None).await
    }

    /// An activity completion that reports whether a continuation's history
    /// prefix still holds (Server #1078).
    pub(crate) async fn complete_activity_continuing(
        &self, task_id: &str, body: Value, protocol: &str, prefix: Option<(i64, &str)>,
    ) -> Result<Value> {
        let stop = result_stop_fields(&body);
        let outcome = self.complete_activity_continuing_once(task_id, body, protocol, prefix).await;
        self.result_as_stop(task_id, &stop, outcome).await
    }

    async fn complete_activity_continuing_once(
        &self, task_id: &str, body: Value, protocol: &str, prefix: Option<(i64, &str)>,
    ) -> Result<Value> {
        // `ActivityOutcomeRecorder` measures the result it would store.
        let (stored, external) = self.prepare_activity_result(&body).await?;
        if let Some(exceeded) = super::memo_limits::Exceeded::payload(self.structural.payload_bytes, &stored) {
            let (failure, blob) =
                super::activity_failures::structural_failure(&exceeded, self.signal_codec.clone()).await?;
            let limit = Some(exceeded);
            return match &*self.storage {
                Storage::Sqlite(store) => store.fail_activity(task_id, body, failure, blob, limit, None).await,
                Storage::Postgres(store) => store.fail_activity(task_id, body, failure, blob, limit, None).await,
                Storage::MySql(store) => store.fail_activity(task_id, body, failure, blob, limit, None).await,
            };
        }
        let polling = super::carried_polls::Config { protocol: Some(protocol), pages: self.history_pages(), default_wait: self.worker_poll_wait() };
        match &*self.storage {
            Storage::Sqlite(store) => store.complete_activity_continuing(task_id, body, external, polling, prefix).await,
            Storage::Postgres(store) => store.complete_activity_continuing(task_id, body, external, polling, prefix).await,
            Storage::MySql(store) => store.complete_activity_continuing(task_id, body, external, polling, prefix).await,
        }
    }
    pub(crate) async fn complete_activity_continuation(
        &self, task_id: &str, body: Value, continuation: super::continuation::Request,
        worker: Option<super::runtime_credentials::Principal>, protocol: &str,
    ) -> Result<Value> {
        let stop = result_stop_fields(&body);
        let outcome = self.complete_activity_continuation_once(task_id, body, continuation, worker, protocol).await;
        self.result_as_stop(task_id, &stop, outcome).await
    }

    async fn complete_activity_continuation_once(
        &self, task_id: &str, body: Value, continuation: super::continuation::Request,
        worker: Option<super::runtime_credentials::Principal>, protocol: &str,
    ) -> Result<Value> {
        let polling = super::carried_polls::Config { protocol: Some(protocol), pages: self.history_pages(), default_wait: self.worker_poll_wait() };
        let replay = match &*self.storage {
            Storage::Sqlite(store) => store.replay_activity_continuation(task_id, &body, polling).await?,
            Storage::Postgres(store) => store.replay_activity_continuation(task_id, &body, polling).await?,
            Storage::MySql(store) => store.replay_activity_continuation(task_id, &body, polling).await?,
        };
        if let Some(answer) = replay { return Ok(answer); }
        let (result, external) = self.prepare_activity_result(&body).await?;
        if super::memo_limits::Exceeded::payload(self.structural.payload_bytes, &result).is_some() {
            return Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "continuation_result_exceeds_budget"));
        }
        let commands = json!({"lease_owner": body["lease_owner"], "workflow_task_attempt": 1, "commands": continuation.commands,
            "cancellation_point": continuation.cancellation_point});
        let (mut commands, command_external) = self.prepare_commands(commands, worker.as_ref()).await?;
        carry_lease_credential(&body, &mut commands);
        match &*self.storage {
            Storage::Sqlite(store) => store.complete_activity_continuation(task_id, body, continuation, external, result,
                commands, command_external, self.transition_codec.clone(), worker, polling, self.structural).await,
            Storage::Postgres(store) => store.complete_activity_continuation(task_id, body, continuation, external, result,
                commands, command_external, self.transition_codec.clone(), worker, polling, self.structural).await,
            Storage::MySql(store) => store.complete_activity_continuation(task_id, body, continuation, external, result,
                commands, command_external, self.transition_codec.clone(), worker, polling, self.structural).await
                .map_err(super::payload_limits::packet_refusal),
        }
    }
    /// A version-2 continuation (Server #1181). Its receipt is the first
    /// read of the store's write transaction, so there is no read probe.
    pub(crate) async fn complete_activity_continuation_v2(
        &self, task_id: &str, body: Value, continuation: super::continuation_v2::Request,
        worker: Option<super::runtime_credentials::Principal>, protocol: &str,
    ) -> Result<Value> {
        let stop = result_stop_fields(&body);
        let outcome = self.complete_activity_continuation_v2_once(task_id, body, continuation, worker, protocol).await;
        self.result_as_stop(task_id, &stop, outcome).await
    }

    async fn complete_activity_continuation_v2_once(
        &self, task_id: &str, body: Value, continuation: super::continuation_v2::Request,
        worker: Option<super::runtime_credentials::Principal>, protocol: &str,
    ) -> Result<Value> {
        let polling = super::carried_polls::Config { protocol: Some(protocol), pages: self.history_pages(), default_wait: self.worker_poll_wait() };
        let (result, external) = self.prepare_activity_result(&body).await?;
        if super::memo_limits::Exceeded::payload(self.structural.payload_bytes, &result).is_some() {
            return Err(refuse(StatusCode::PAYLOAD_TOO_LARGE, "continuation_result_exceeds_budget"));
        }
        let commands = json!({"lease_owner": body["lease_owner"], "workflow_task_attempt": 1,
            "commands": continuation.commands, "sticky_cache": continuation.sticky_cache,
            "cancellation_point": continuation.cancellation_point});
        let (mut commands, command_external) = self.prepare_commands(commands, worker.as_ref()).await?;
        // The nested completion returns the tail and carries only an
        // activity it created.
        commands["continuation_tail"] = json!({"version": super::continuation_tail::VERSION});
        if let Some(poll) = body.get("activity_poll") {
            commands["activity_poll"] = poll.clone();
        }
        carry_lease_credential(&body, &mut commands);
        match &*self.storage {
            Storage::Sqlite(store) => store.complete_activity_continuation_v2(task_id, body, continuation, external, result,
                commands, command_external, self.transition_codec.clone(), worker, polling, self.structural).await,
            Storage::Postgres(store) => store.complete_activity_continuation_v2(task_id, body, continuation, external, result,
                commands, command_external, self.transition_codec.clone(), worker, polling, self.structural).await,
            Storage::MySql(store) => store.complete_activity_continuation_v2(task_id, body, continuation, external, result,
                commands, command_external, self.transition_codec.clone(), worker, polling, self.structural).await
                .map_err(super::payload_limits::packet_refusal),
        }
    }
    delegate!(continuation_history(task_id: &str, body: Value) -> Result<Value>);
    delegate!(heartbeat_activity(task_id: &str, body: Value) -> Result<Value>);
    delegate!(activity_status(task_id: &str, body: Value) -> Result<Value>);
    delegate!(renew_activity_lease(task_id: &str, body: Value) -> Result<Value>);
    delegate!(admit_activity_delivery(task_id: &str, body: Value) -> Result<Value>);
    delegate!(release_activity_delivery(task_id: &str, body: Value) -> Result<Value>);
    delegate!(workflow_in_namespace(workflow_id: &str) -> Result<bool>);
    delegate!(bridge_identity_receipt(workflow_id: &str, kind: &str, identity: &str) -> Result<Option<(String, Value)>>);
    delegate!(nexus_operations(workflow_id: &str, run_id: Option<&str>, limit: i64) -> Result<Vec<Value>>);
    delegate!(service_catalog_list(query: &[(String, String)], catalog: super::service_catalog::Catalog) -> Result<Value>);
    delegate!(service_catalog_show(query: &[(String, String)], catalog: super::service_catalog::Catalog, id: &str) -> Result<Value>);
    delegate!(list_service_endpoints() -> Result<Value>);
    delegate!(create_service_endpoint(input: Value) -> Result<Value>);
    delegate!(show_service_endpoint(name: &str) -> Result<Value>);
    delegate!(update_service_endpoint(name: &str, input: Value) -> Result<Value>);
    delegate!(delete_service_endpoint(name: &str) -> Result<Value>);
    delegate!(list_services(endpoint: &str) -> Result<Value>);
    delegate!(create_service(endpoint: &str, input: Value) -> Result<Value>);
    delegate!(show_service(endpoint: &str, service: &str) -> Result<Value>);
    delegate!(update_service(endpoint: &str, service: &str, input: Value) -> Result<Value>);
    delegate!(delete_service(endpoint: &str, service: &str) -> Result<Value>);
    delegate!(list_operations(endpoint: &str, service: &str) -> Result<Value>);
    delegate!(create_operation(endpoint: &str, service: &str, input: Value) -> Result<Value>);
    delegate!(show_operation(names: [&str; 3]) -> Result<Value>);
    delegate!(update_operation(names: [&str; 3], input: Value) -> Result<Value>);
    delegate!(delete_operation(names: [&str; 3]) -> Result<Value>);
    delegate!(service_operation_exists(names: [&str; 3]) -> Result<()>);
    delegate!(service_call_exists(names: [&str; 3], id: &str) -> Result<()>);
    delegate!(validate_service_call_search_attributes(attributes: Value) -> Result<()>);
    delegate!(execute_service_call(names: [&str; 3], execution: super::service_calls::Execution, caller: super::service_calls::Caller,
        codec: Arc<Semaphore>, limits: super::StructuralLimits) -> Result<super::service_calls::Executed>);
    delegate!(executed_service_call(names: [&str; 3], id: String, handler: Option<Value>) -> Result<(StatusCode, Value)>);
    delegate!(deferred_service_calls(caller_run: &str) -> Result<Vec<String>>);
    delegate!(recoverable_service_calls() -> Result<Vec<String>>);
    delegate!(claim_service_call_dispatch(call_id: &str, lease_seconds: i64) -> Result<Option<super::service_calls::handlers::Dispatch>>);
    delegate!(finish_service_call_dispatch(call_id: &str, dispatched: super::service_calls::handlers::Dispatched) -> Result<()>);
    delegate!(carrier_dispatch_target(call_id: &str) -> Result<Option<super::service_calls::carriers::CarrierTarget>>);
    delegate!(await_service_call(call_id: &str, seconds: i64) -> Result<()>);
    delegate!(show_service_call(names: [&str; 3], id: &str) -> Result<Value>);
    delegate!(cancel_service_call(names: [&str; 3], id: &str, reason: Option<String>) -> Result<(StatusCode, Value)>);
    delegate!(import_existing_run(run_id: &str) -> Result<Option<super::workflow_import::ExistingRun>>);
    delegate!(import_instance_namespace(instance_id: &str) -> Result<Option<String>>);
    delegate!(import_target_preflight(target: &super::workflow_import::Target) -> std::result::Result<Option<super::workflow_import::TargetRefusal>, String>);
    delegate!(import_write(plan: &super::workflow_import::Plan) -> std::result::Result<super::workflow_import::Rows, super::workflow_import::ImportFailure>);
    delegate!(projected_current_run(workflow_id: &str) -> Result<Option<String>>);
    delegate!(projected_run(workflow_id: &str, run_id: &str) -> Result<Option<String>>);
    /// The namespace this runtime's store serves.
    pub(crate) fn namespace_name(&self) -> String {
        match &*self.storage {
            Storage::Sqlite(store) => store.namespace_name(),
            Storage::Postgres(store) => store.namespace_name(),
            Storage::MySql(store) => store.namespace_name(),
        }
    }
    delegate!(acknowledge_activity_cancellation(task_id: &str, body: Value) -> Result<Value>);
    delegate!(open_cancellation_scope(task_id: &str, body: Value) -> Result<(axum::http::StatusCode, Value)>);
    delegate!(prepare_cancellation_scope(task_id: &str, body: Value) -> Result<(axum::http::StatusCode, Value)>);
    delegate!(deliver_cancellation_scope(task_id: &str, body: Value) -> Result<(axum::http::StatusCode, Value)>);
    /// The arguments of a local activity and its result, as references
    /// verified before the store reads them.
    async fn prepare_local_payload(&self, value: &Value) -> Result<super::external_resolution::PreparedCommands> {
        self.verify_references(vec![(value, false)]).await
    }
    pub(crate) async fn prepare_local_activity(&self, task_id: &str, body: Value, protocol: &str, recover: bool)
        -> Result<(axum::http::StatusCode, Value)>
    {
        let external = self.prepare_local_payload(&body["descriptor"]["arguments"]).await?;
        self.admit_local_activity(task_id, body, protocol, recover, external).await
    }
    delegate!(admit_local_activity(task_id: &str, body: Value, protocol: &str, recover: bool,
        external: super::external_resolution::PreparedCommands) -> Result<(axum::http::StatusCode, Value)>);
    pub(crate) async fn local_activity_operation(&self, task_id: &str, attempt_id: &str,
        operation: super::prepared_local_attempts::Operation, body: Value) -> Result<(axum::http::StatusCode, Value)>
    {
        let external = self.prepare_local_payload(&body["report"]["result"]).await?;
        self.apply_local_activity_operation(task_id, attempt_id, operation, body, external).await
    }
    delegate!(apply_local_activity_operation(task_id: &str, attempt_id: &str, operation: super::prepared_local_attempts::Operation,
        body: Value, external: super::external_resolution::PreparedCommands) -> Result<(axum::http::StatusCode, Value)>);
    /// `POST /worker/activity-tasks/{taskId}/fail`. With cause admission on,
    /// `raw` must not repeat a member, and after the ordinary validation the
    /// cause list is admitted before anything durable is read or written
    /// (Server #1477). With it off, a supplied list is ignored as
    /// published Native ignored it.
    pub(crate) async fn fail_activity(&self, task_id: &str, body: Value, raw: &[u8]) -> Result<Value> {
        let stop = result_stop_fields(&body);
        let outcome = self.fail_activity_once(task_id, body, raw).await;
        self.result_as_stop(task_id, &stop, outcome).await
    }

    /// Server #1991: a result refused as stale (409 `stale_attempt`) may be
    /// the stop of an attempt a scope fence cancelled under
    /// `wait_cancellation_completed`. The store records that stop once and
    /// wakes the held delivery; the answer stays the refusal.
    async fn result_as_stop(&self, task_id: &str, stop: &Value, outcome: Result<Value>) -> Result<Value> {
        let stale = match &outcome {
            Err(super::RuntimeError::Protocol { status, response }) => {
                *status == StatusCode::CONFLICT && response["reason"] == "stale_attempt"
            }
            Err(super::RuntimeError::Refused { status, reason }) => *status == StatusCode::CONFLICT && *reason == "stale_attempt",
            _ => false,
        };
        if stale {
            match &*self.storage {
                Storage::Sqlite(store) => store.acknowledge_cancellation_by_result(task_id, stop).await?,
                Storage::Postgres(store) => store.acknowledge_cancellation_by_result(task_id, stop).await?,
                Storage::MySql(store) => store.acknowledge_cancellation_by_result(task_id, stop).await?,
            };
        }
        outcome
    }

    async fn fail_activity_once(&self, task_id: &str, body: Value, raw: &[u8]) -> Result<Value> {
        let strict = self.activity_failure_causes_enabled();
        if strict {
            super::failure_causes::refuse_duplicate_members(raw)?;
        }
        let (failure, blob) =
            super::activity_failures::prepare_failure(&body, self.signal_codec.clone()).await?;
        let causes = if strict { super::failure_causes::from_report(&body)? } else { None };
        match &*self.storage {
            Storage::Sqlite(store) => store.fail_activity(task_id, body, failure, blob, None, causes).await,
            Storage::Postgres(store) => store.fail_activity(task_id, body, failure, blob, None, causes).await,
            Storage::MySql(store) => store.fail_activity(task_id, body, failure, blob, None, causes).await,
        }
    }
}

/// An activity continuation completes the workflow task inside the same
/// request, and that nested completion proves the same lease owner. Carry the
/// caller's registration token so the nested lease check sees the credential
/// the outer activity request presented.
/// The fields a stale result's stop check reads (Server #1991): the attempt,
/// its owner and the owner's lease credential, without the result payload.
fn result_stop_fields(body: &Value) -> Value {
    let mut fields = serde_json::Map::new();
    for key in ["activity_attempt_id", "lease_owner", "registration_token"] {
        if let Some(value) = body.get(key) {
            fields.insert(key.to_owned(), value.clone());
        }
    }
    Value::Object(fields)
}

fn carry_lease_credential(body: &Value, commands: &mut Value) {
    if let Some(token) = body.get("registration_token") {
        commands["registration_token"] = token.clone();
    }
}
