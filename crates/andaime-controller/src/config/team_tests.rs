//! A new project gets a team that can be carried.

use super::*;
use crate::config::Config;
use crate::config::project::ProjectConfig;
use crate::config::testkit::err;
use crate::config::written::project_config_toml;

#[test]
fn a_new_project_gets_no_more_agents_than_are_carried() {
    assert_eq!((project_agents(0, 0), project_agents(64, 200)), (30, 30));
    assert_eq!((project_agents(8, 0), project_agents(8, 12), project_agents(0, 24)), (16, 12, 24));
    assert_eq!(project_agents(1, 1), 2, "one of each role");
}

#[test]
fn a_new_project_has_agents_for_its_outcomes_and_settings_a_file_can_hold() {
    let agents = |agents| {
        let (_, clusters) = new_project(agents);
        clusters.iter().map(|c| (c.id.clone(), c.role(), c.agents)).collect::<Vec<_>>()
    };
    let team = |build| {
        let cluster = |id: &str, role, n| (id.to_owned(), role, n);
        vec![
            cluster("build", Role::Builder, build),
            cluster("research", Role::Researcher, 10),
            cluster("plan", Role::Researcher, 10),
        ]
    };
    assert_eq!((agents(PROJECT_AGENTS), agents(45)), (team(10), team(25)), "as many as was asked for");
    assert_eq!((agents(20), agents(1_000)), (team(10), team(236)));
    let small = |n| agents(n).into_iter().map(|(_, _, agents)| agents).collect::<Vec<_>>();
    assert_eq!((small(0), small(3), small(4)), (vec![1, 1], vec![2, 1], vec![2, 1, 1]), "of a few most build");
    assert_eq!((small(6), small(12), small(19)), (vec![4, 1, 1], vec![8, 2, 2], vec![13, 3, 3]));
    let most = |agents| {
        let (project, clusters) = new_project(agents);
        (project.pool_autoscale, project.most_agents(&clusters))
    };
    assert_eq!((most(20), most(30), most(200)), ((true, 128), (true, 128), (false, 200)));
    assert_eq!((most(2), most(6), most(19)), ((false, 2), (false, 6), (false, 19)), "as many as was asked for");
    assert_eq!((new_project(19).0.wave_tasks, new_project(20).0.wave_tasks), (0, WAVE_TASKS));

    let (project, clusters) = new_project(PROJECT_AGENTS);
    assert_eq!(project.lease_model, LeasePolicy::Optimistic);
    assert!(project.gate.pre_gate && project.checks.iter().all(|c| c.pre_gate && c.gate));
    let mut made = ProjectConfig { project, clusters, ..ProjectConfig::default() };
    let text = project_config_toml(&made).unwrap();
    // Reading it spells out the role that each master implies.
    made.clusters.iter_mut().for_each(|c| c.role = Some(c.role()));
    let read = Config::parse(&text).unwrap().validated().unwrap();
    let again = ProjectConfig { project: read.project, clusters: read.clusters, ..ProjectConfig::default() };
    assert_eq!(project_config_toml(&again).unwrap(), project_config_toml(&made).unwrap());
    // A file that says nothing means what it always meant.
    let old = Config::parse("").unwrap();
    assert_eq!((old.project.lease_model, old.project.gate.pre_gate), (LeasePolicy::Legacy, false));
    assert_eq!((again.project.wave_tasks, old.project.wave_tasks), (WAVE_TASKS, 0));
    assert!(err("[project]\nwave_tasks = 19\n").contains("project.wave_tasks"));
    assert_eq!(old.clusters.iter().map(|c| c.agents).sum::<u32>(), 0);
}
