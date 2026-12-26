pub mod desync_repro;
pub mod legacy;
pub mod net;
pub mod state;

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::assertions::{
    DeterminismVerdict, RealtimeReplicationVerdict, RoomStructureVerdict, ToleranceConfig,
    WindowAnalysis,
};
use crate::cluster::ExecutionMode;
use crate::network_profile::{ImpairmentMode, NetworkProfile};
use crate::observer::PeerHashCheckReport;

/// Logical suite group used by `--suite`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScenarioSuite {
    Legacy,
    Repro,
    State,
    Net,
    Stress,
}

impl ScenarioSuite {
    pub fn name(self) -> &'static str {
        match self {
            Self::Legacy => "legacy",
            Self::Repro => "repro",
            Self::State => "state",
            Self::Net => "net",
            Self::Stress => "stress",
        }
    }
}

/// Execution context passed into each scenario.
#[derive(Debug, Clone)]
pub struct ScenarioContext {
    pub mode: ExecutionMode,
    pub tick_rate_hz: u32,
    pub seed: u64,
    pub iteration: usize,
    pub profile: NetworkProfile,
    pub impairment: ImpairmentMode,
    pub duration_secs: Option<u64>,
    pub run_id: String,
    pub artifact_dir: Option<PathBuf>,
    pub tolerances: ToleranceConfig,
}

impl ScenarioContext {
    /// Generates a unique room ID isolated per run and scenario so parallel runs never collide.
    pub fn unique_room(&self, suffix: &str) -> String {
        format!("{}-{suffix}", self.run_id)
    }

    pub fn scenario_artifact_dir(&self, scenario_slug: &str) -> Option<PathBuf> {
        self.artifact_dir.as_ref().map(|d| d.join(scenario_slug))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ScenarioStatus {
    Pass,
    Fail,
    Skip,
}

/// Structured outcome of a single scenario execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioOutcome {
    pub id: String,
    pub name: String,
    pub suite: ScenarioSuite,
    pub mode: ExecutionMode,
    pub iteration: usize,
    pub seed: u64,
    pub peers_expected: usize,
    pub status: ScenarioStatus,
    pub duration_secs: f64,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_structure: Option<RoomStructureVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replication: Option<RealtimeReplicationVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub determinism: Option<DeterminismVerdict>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub windows: Vec<WindowAnalysis>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub hash_checks: BTreeMap<String, PeerHashCheckReport>,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub extra: serde_json::Value,
}

pub type ScenarioFn = fn(&ScenarioContext) -> ScenarioOutcome;

/// Descriptor for a registered scenario.
#[derive(Clone, Copy)]
pub struct ScenarioSpec {
    pub id: &'static str,
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub suite: ScenarioSuite,
    pub peer_count: usize,
    pub requires_process_mode: bool,
    pub description: &'static str,
    pub run: ScenarioFn,
}

impl ScenarioSpec {
    pub fn matches_query(&self, query: &str) -> bool {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return true;
        }
        self.id.to_ascii_lowercase().contains(&q)
            || self.name.to_ascii_lowercase().contains(&q)
            || self
                .aliases
                .iter()
                .any(|a| a.to_ascii_lowercase().contains(&q))
    }
}

pub fn all_scenarios() -> Vec<ScenarioSpec> {
    let mut out = legacy::scenarios();
    out.extend(desync_repro::scenarios());
    out.extend(state::scenarios());
    out.extend(net::scenarios());
    out
}
