//! One project's Overview, put together from what the store, the hub and the limiters say at one moment.

mod parts;

use super::attention::{MAX_ATTENTION, health_attention, health_limit, limit_now};
use super::desk::desk;
use super::health::{RunRows, run_health};
use super::{
    Agents, At, Attention, Desk, GateSetup, HealthOverall, Limit, Overview, OverviewSource, Own, ProviderPressure,
    Review, RunHealth, Throughput, WorkerCapacity, in_line, phases, pressure_from_limiters, slots,
};
use crate::config::ProjectConfig;
use crate::hub::LiveWorker;
use crate::run::Spend;
use crate::run::desk::rules::{self, Triage};
use crate::run::flow::FlowLimits;
use crate::run::prove::shown::{Shown, shown};
use crate::run::prove::{look, wave};
use crate::run::seats::{self, Seats};
use crate::run::shots::Shot;
use andaime_provider::LimiterSnapshot;
use andaime_store::{AgentRow, CardRow, EventRow, ReviewRow, RunRow, Store, StoreError, TaskRow, TestSample, now_ms};
use futures::try_join;
use parts::{controller, gate, mesh};
use std::collections::{HashMap, HashSet};

/// Events in `Overview::recent`: more than the controller records between two pushes.
const RECENT_EVENTS: u32 = 16;
/// Active task titles a cluster card lists under "Working on".
pub(super) const MAX_CLUSTER_TASKS: usize = 3;

/// A project's run at one moment: what everything else is looked up for.
pub(super) struct Moment<'a> {
    source: &'a OverviewSource,
    project: &'a ProjectConfig,
    /// The events and calls of this run and of the whole controller, no other project's.
    store: Store,
    now: i64,
    pub(super) run: RunRow,
    run_no: u32,
    samples: Vec<TestSample>,
    /// How many workers there are, online or not.
    enrolled: usize,
    /// Those that are not retired.
    agents: Vec<AgentRow>,
    by_cluster: HashMap<String, Agents>,
    open_tasks: Vec<TaskRow>,
    live: Vec<LiveWorker>,
    limiters: Vec<LimiterSnapshot>,
    throughput: Throughput,
}

/// What is looked up for a [`Moment`].
pub(super) struct Found {
    health: RunHealth,
    /// `None` once the run is done.
    seats: Option<Seats>,
    triage: Triage,
    pub(super) cards: Vec<CardRow>,
    recent: Vec<EventRow>,
    /// Those of the events that are surely about this project, by id.
    surely_ours: HashSet<i64>,
    outcomes: Option<Shown>,
    reviews: Vec<ReviewRow>,
    brief: Option<look::Shown>,
    planning: Option<wave::Shown>,
    shots: Vec<Shot>,
}

impl<'a> Moment<'a> {
    pub(super) async fn of(source: &'a OverviewSource, project: &'a ProjectConfig) -> Result<Self, StoreError> {
        let run = source.store.current_run(project.id()).await?;
        let store = source.store.for_run(run.id);
        let now = now_ms();
        // Side by side, here and below: one after the other, these reads added up to seconds.
        let (run_no, counts, samples, enrolled, mut agents, open_tasks) = try_join!(
            store.run_number(&run),
            store.agent_counts(run.id),
            store.test_samples(run.id),
            store.list_workers(),
            store.agents(run.id),
            store.open_tasks(run.id),
        )?;
        let limiters = source.limiter_snapshots();
        let throughput = source.throughput(now, &limiters);
        let mut by_cluster: HashMap<String, Agents> = HashMap::new();
        for count in counts {
            by_cluster.entry(count.cluster).or_default().add(&count.state, count.n);
        }
        agents.retain(|a| !a.is_retired());
        let (enrolled, live) = (enrolled.len(), source.hub.live_workers());
        Ok(Self {
            source,
            project,
            store,
            now,
            run,
            run_no,
            samples,
            enrolled,
            agents,
            by_cluster,
            open_tasks,
            live,
            limiters,
            throughput,
        })
    }

    pub(super) async fn look_up(&self, spend: Vec<Spend>) -> Result<Found, StoreError> {
        let capacity = WorkerCapacity::of(&self.live, &self.project.project.exclude_workers);
        let pressure = self.pressure();
        let rows =
            RunRows { run_id: self.run.id, run: Some(&self.run), open_tasks: &self.open_tasks, agents: &self.agents };
        let online = self.live.iter().map(|w| w.id.clone()).collect();
        let (store, all, project, run) = (&self.store, &self.source.store, self.project.id(), self.run.id);
        let (health, seats, triage, cards, (recent, surely_ours), outcomes, reviews, brief, planning, shots) = try_join!(
            Box::pin(run_health(store, rows, self.gate_setup(), capacity, &pressure, self.now)),
            self.seats(),
            Box::pin(rules::gather(store, run, online, spend, self.now)),
            store.open_cards(run),
            self.recent(),
            Box::pin(shown(all, project, run)),
            store.recent_reviews(run, 4),
            Box::pin(look::shown(all, project, run)),
            Box::pin(wave::shown(all, project)),
            Box::pin(self.source.shots.newest(all, run)),
        )?;
        Ok(Found { health, seats, triage, cards, recent, surely_ours, outcomes, reviews, brief, planning, shots })
    }

    /// What the AI accounts answer now, and who waits for them.
    fn pressure(&self) -> ProviderPressure {
        let source = self.source;
        let mut pressure = pressure_from_limiters(&self.limiters, Some(self.throughput.turns_per_min));
        pressure.apply_telemetry(&source.limiters.iter().map(|l| l.telemetry()).collect::<Vec<_>>());
        if let Some(at_work) = source.hub.supervisors().iter().find(|s| s.run_id() == self.run.id) {
            pressure.in_line = in_line(&at_work.schedulers());
        }
        pressure
    }

    fn gate_setup(&self) -> GateSetup {
        let project = &self.project.project;
        GateSetup {
            parallelism: project.gate_parallelism,
            batch: project.gate_batch_size,
            per_worker: project.gate_per_worker,
            limits: FlowLimits {
                gate_parallelism: project.gate_parallelism.clamp(1, crate::config::MAX_GATE_PARALLELISM),
                gate_queue_limit: project.gate_queue_limit,
                gate_wip_limit: project.gate_wip_limit,
                builders: project.most_builders(&self.project.clusters),
                ..FlowLimits::default()
            },
        }
    }

    async fn seats(&self) -> Result<Option<Seats>, StoreError> {
        if self.run.done_at.is_some() {
            return Ok(None);
        }
        let seats = seats::shown(&self.source.store, self.run.id, &self.agents, self.now).await?;
        Ok(Some(if self.run.paused { seats.paused() } else { seats }))
    }

    /// The latest events, and the ids of those that are surely about this project.
    async fn recent(&self) -> Result<(Vec<EventRow>, HashSet<i64>), StoreError> {
        let mut recent = self.store.recent_events(RECENT_EVENTS).await?;
        let surely_ours = rules::keep_own(&self.store, self.run.id, &mut recent).await?;
        Ok((recent, surely_ours))
    }

    /// `pictures`: those that the owner is asked about, by the card's id.
    pub(super) fn overview(
        self,
        found: Found,
        pictures: &HashMap<i64, Vec<Shot>>,
        signed_in: &'static str,
    ) -> Overview {
        let (health, recent) = (found.health, found.recent);
        let (own_attention, own_desk) = self.lists(found.triage.own(), &found.cards, &health, pictures);
        let own = Own {
            attention: own_attention,
            desk: own_desk,
            recent: recent.iter().filter(|e| found.surely_ours.contains(&e.id)).cloned().collect(),
        };
        let (attention, desk) = self.lists(found.triage, &found.cards, &health, pictures);
        let steps = &self.project.project.phases;
        let elapsed_ms = self.elapsed_ms();
        Overview {
            demo: false,
            project: self.heading(),
            phases: phases(steps, steps.iter().position(|p| *p == self.run.phase).unwrap_or(0)),
            elapsed_ms,
            slots: slots(&self.limiters),
            agents: self.by_cluster.values().fold(Agents::default(), Agents::plus),
            seats: found.seats,
            tests: self.tests(),
            gate: gate(&health),
            throughput: self.throughput,
            workers: self.workers(),
            limit: self.limit(&health),
            clusters: self.clusters(),
            selected: None,
            attention,
            desk: Some(desk),
            chart: self.chart(elapsed_ms),
            reviews: found.reviews.into_iter().map(|r| Review { at: At::Ms(r.at), text: r.summary }).collect(),
            controller: controller(&health, signed_in),
            spend: Vec::new(),
            outcomes: found.outcomes,
            brief: found.brief,
            planning: found.planning,
            shots: found.shots,
            results: None,
            recent,
            services: self.source.hub.services().map(|s| s.used_by(self.project.id())).unwrap_or_default(),
            own: Some(own),
            mesh: Some(mesh(self.agents, &self.live)),
        }
    }

    /// What the owner has to look at, and the desk.
    fn lists(
        &self,
        triage: Triage,
        cards: &[CardRow],
        health: &RunHealth,
        pictures: &HashMap<i64, Vec<Shot>>,
    ) -> (Vec<Attention>, Desk) {
        let (items, mut desk) = desk(triage, cards, health, self.now);
        desk.show(pictures);
        // The balance alarm is listed from the live balance while it lasts (`with_spend`).
        // Live health issues come before event-driven items: a silent stall has no event of its own.
        let attention = health.issues.iter().map(health_attention).chain(items).take(MAX_ATTENTION);
        (attention.collect(), desk)
    }

    /// A done run's clock and chart stop when it was done.
    fn elapsed_ms(&self) -> i64 {
        self.run.done_at.unwrap_or(self.now).saturating_sub(self.run.started_at)
    }

    /// What holds the run up most, if anything does.
    fn limit(&self, health: &RunHealth) -> Option<Limit> {
        let provider = self.limiters.iter().find_map(limit_now);
        let of_run = health_limit(health);
        if health.overall == HealthOverall::Bad { of_run.or(provider) } else { provider.or(of_run) }
    }
}
