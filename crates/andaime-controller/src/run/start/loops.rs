//! The loops of a run, in the order they start: who listens comes before who speaks.

use super::reads::read_tools;
use super::wind_down::gate_workers_back;
use super::{GATE_WORKERS_WAIT, Wired};
use crate::config::Config;
use crate::run::desk::{Desk, run_desk};
use crate::run::dispatch::Dispatcher;
use crate::run::feed::run_feeder;
use crate::run::gate::crowded::run_splitter;
use crate::run::gate::repair::run_mender;
use crate::run::gate::{GateExec, GateMetrics, HubExec, run_gate_with_control};
use crate::run::overseer::{AgentControl, Overseer, Told, run_overseer};
use crate::run::pace::run_pacer;
use crate::run::plan::{PlanAsk, REPLAN_QUEUE, run_plan_master};
use crate::run::pool::PoolBalancer;
use crate::run::prove::{run_apart, run_critic, run_prover, run_walker, run_yours};
use crate::run::seats::run_seats;
use crate::run::supervisor::Supervisor;
use crate::run::tidy::run_tidier;
use crate::run::watch::run_watch;
use crate::run::{LiveSessions, RunCtx};
use andaime_store::AgentState;
use async_trait::async_trait;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::task::TaskTracker;

impl Wired {
    /// Starts every loop of the run.
    pub(super) fn start_loops(&self, config: &Config) -> TaskTracker {
        let loops = TaskTracker::new();
        let (replan, requests) = mpsc::channel(REPLAN_QUEUE);
        // The listeners first: each subscribes before it is spawned, so it hears the others.
        self.start_listeners(&loops, config, replan);
        self.start_gate(&loops);
        self.start_work(&loops, config, requests);
        loops.close();
        loops
    }

    /// A snapshot closure over the supervisor's live sessions. Each listener gets its own.
    fn live(&self) -> LiveSessions {
        let (sup, told) = (self.supervisor.clone(), self.supervisor.clone());
        LiveSessions::new(move || sup.working_on()).with_tell(move |task, found| told.found_late(task, found))
    }

    /// Who hears what the others do: the feeder, the overseer, the desk and the watch.
    fn start_listeners(&self, loops: &TaskTracker, config: &Config, replan: mpsc::Sender<PlanAsk>) {
        let ctx = &self.ctx;
        let control: Arc<dyn AgentControl> = Arc::new(SupervisorControl(self.supervisor.clone()));
        loops.spawn(run_feeder(ctx.clone(), self.supervisor.clone(), replan.clone()));
        let overseer = Overseer {
            control: Arc::clone(&control),
            replan,
            phases: config.project.phases.clone(),
            live: self.live(),
        };
        loops.spawn(run_overseer(ctx.clone(), overseer));
        if config.desk.enabled {
            let every = Duration::from_secs(u64::from(config.desk.every_secs));
            loops.spawn(run_desk(ctx.clone(), Desk { every }));
        }
        loops.spawn(run_watch(ctx.clone(), control));
    }

    /// The merge gate, and what else runs commands on main with its hands.
    fn start_gate(&self, loops: &TaskTracker) {
        let ctx = &self.ctx;
        let exec: Arc<dyn GateExec> = Arc::new(HubExec::of_run(ctx));
        let metrics = Arc::new(GateMetrics::new());
        if !ctx.settings.only_reads() {
            try_goals(loops, ctx, &exec);
        }
        loops.spawn(run_seats(ctx.clone(), Arc::clone(&exec)));
        loops.spawn({
            let (ctx, exec, control, live) =
                (ctx.clone(), Arc::clone(&exec), Arc::clone(&self.gate_control), self.live());
            async move {
                gate_workers_back(&ctx, GATE_WORKERS_WAIT).await;
                run_gate_with_control(ctx, exec, control, metrics, live).await;
            }
        });
        loops.spawn(run_tidier(ctx.clone(), exec));
    }

    /// Who gives out work and sees that there is some: up to the plan master and the pool.
    fn start_work(&self, loops: &TaskTracker, config: &Config, requests: mpsc::Receiver<PlanAsk>) {
        let ctx = &self.ctx;
        loops.spawn(run_pacer(ctx.clone()));
        loops.spawn(run_mender(ctx.clone()));
        loops.spawn(run_splitter(ctx.clone()));
        let dispatcher = Dispatcher::new(ctx.clone(), Arc::clone(&self.link), self.supervisor.clone());
        loops.spawn(dispatcher.with_gate_control(Arc::clone(&self.gate_control)).run());
        loops.spawn(run_plan_master(ctx.clone(), read_tools(ctx, &self.link), self.live(), requests));
        let rebalance = config.project.rebalance_agents;
        if rebalance || ctx.settings.pool.autoscale {
            let every = Duration::from_secs(u64::from(config.project.rebalance_every_secs));
            let balancer = PoolBalancer::new(ctx.clone(), self.supervisor.clone(), every);
            loops.spawn(balancer.with_rebalance(rebalance).run());
        }
    }
}

/// The loops that write tests for the goals and try them on main: they start what was built, so a project whose
/// agents only read has none.
fn try_goals(loops: &TaskTracker, ctx: &RunCtx, gate_exec: &Arc<dyn GateExec>) {
    loops.spawn({
        let (ctx, exec) = (ctx.clone(), Arc::clone(gate_exec));
        async move {
            gate_workers_back(&ctx, GATE_WORKERS_WAIT).await;
            run_prover(ctx, exec).await;
        }
    });
    loops.spawn({
        let (ctx, exec) = (ctx.clone(), Arc::clone(gate_exec));
        async move {
            gate_workers_back(&ctx, GATE_WORKERS_WAIT).await;
            run_apart(ctx, exec).await;
        }
    });
    loops.spawn({
        let (ctx, exec) = (ctx.clone(), Arc::clone(gate_exec));
        async move {
            gate_workers_back(&ctx, GATE_WORKERS_WAIT).await;
            run_walker(ctx, exec).await;
        }
    });
    loops.spawn({
        let (ctx, exec) = (ctx.clone(), Arc::clone(gate_exec));
        async move {
            gate_workers_back(&ctx, GATE_WORKERS_WAIT).await;
            run_critic(ctx, exec).await;
        }
    });
    loops.spawn(run_yours(ctx.clone(), Arc::clone(gate_exec)));
}

/// The overseer's and the watchdogs' hands on the agents: the supervisor.
struct SupervisorControl(Supervisor);

#[async_trait]
impl AgentControl for SupervisorControl {
    async fn pause(&self, agent: &str, reason: &str) {
        // At the next turn boundary, as the contract says: the turn's work is kept.
        if let Err(e) = self.0.hold(agent, AgentState::Paused, reason).await {
            tracing::warn!(%agent, error = %e, "could not pause an agent");
        }
    }

    async fn resume(&self, agent: &str) -> Result<(), String> {
        self.0.resume(agent).await.map(drop).map_err(|e| e.to_string())
    }

    async fn message(&self, agent: &str, text: &str) -> Told {
        self.0.tell(agent, text).await
    }

    async fn release(&self, agent: &str, task: &str) {
        if let Err(e) = self.0.take_task(agent, task, "split").await {
            tracing::warn!(%agent, %task, error = %e, "could not take a task off its agent");
        }
    }
}
