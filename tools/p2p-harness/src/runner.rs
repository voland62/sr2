use std::fs;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::assertions::ToleranceConfig;
use crate::bot::DEFAULT_TICK_RATE_HZ;
use crate::cluster::{ExecutionMode, ensure_process_binaries};
use crate::network_profile::{ImpairmentMode, NetworkProfile};
use crate::scenarios::{
    ScenarioContext, ScenarioOutcome, ScenarioSpec, ScenarioStatus, ScenarioSuite, all_scenarios,
};

/// Parsed options for the suite runner.
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    pub mode: ExecutionMode,
    pub suite: Option<String>,
    pub scenario: Option<String>,
    pub positional_filter: Option<String>,
    pub peers_filter: Option<usize>,
    pub profile: NetworkProfile,
    pub impairment: ImpairmentMode,
    pub seed: u64,
    pub repeat: usize,
    pub duration_secs: Option<u64>,
    pub tick_rate_hz: u32,
    pub artifacts_root: PathBuf,
    pub save_artifacts: bool,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            mode: ExecutionMode::InProcess,
            suite: None,
            scenario: None,
            positional_filter: None,
            peers_filter: None,
            profile: NetworkProfile::Local,
            impairment: ImpairmentMode::None,
            seed: 0x5EED_1501,
            repeat: 1,
            duration_secs: None,
            tick_rate_hz: DEFAULT_TICK_RATE_HZ,
            artifacts_root: PathBuf::from("target/test-artifacts/p2p"),
            save_artifacts: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunConfigArtifact {
    pub run_id: String,
    pub git_revision: String,
    pub mode: ExecutionMode,
    pub suite: Option<String>,
    pub scenario: Option<String>,
    pub filter: Option<String>,
    pub peers_filter: Option<usize>,
    pub profile: NetworkProfile,
    pub impairment: ImpairmentMode,
    pub seed: u64,
    pub repeat: usize,
    pub duration_secs: Option<u64>,
    pub tick_rate_hz: u32,
    pub tolerances: ToleranceConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReportArtifact {
    pub run_id: String,
    pub git_revision: String,
    pub mode: ExecutionMode,
    pub total_duration_secs: f64,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub outcomes: Vec<ScenarioOutcome>,
}

fn detect_git_revision() -> String {
    Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn generate_run_id(mode: ExecutionMode, seed: u64) -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let pid = std::process::id();
    format!("run-{ts}-{pid}-{}-{seed:x}", mode.name())
}

fn select_scenarios(cfg: &RunnerConfig) -> Result<Vec<ScenarioSpec>, String> {
    let all = all_scenarios();
    let mut selected = Vec::new();

    for spec in all {
        if let Some(ref suite_name) = cfg.suite {
            let s = suite_name.trim().to_ascii_lowercase();
            let matches_suite = match s.as_str() {
                "all" => true,
                "legacy" => spec.suite == ScenarioSuite::Legacy,
                "repro" => spec.suite == ScenarioSuite::Repro,
                "state" => spec.suite == ScenarioSuite::State,
                "net" => spec.suite == ScenarioSuite::Net,
                "stress" => spec.suite == ScenarioSuite::Stress,
                other => {
                    return Err(format!(
                        "unknown --suite '{other}' (expected: legacy, repro, state, net, stress, all)"
                    ));
                }
            };
            if !matches_suite {
                continue;
            }
        } else if cfg.scenario.is_none() && cfg.positional_filter.is_none() {
            // Default when no --suite/--scenario/filter is passed:
            // run legacy quick checks in in-process; in process mode run local matrix
            // (legacy until STATE/NET are added; repro & stress are invoked explicitly).
            if cfg.mode == ExecutionMode::InProcess && spec.suite != ScenarioSuite::Legacy {
                continue;
            }
            if cfg.mode == ExecutionMode::Process
                && matches!(spec.suite, ScenarioSuite::Stress | ScenarioSuite::Repro)
            {
                continue;
            }
        }

        if let Some(ref sc) = cfg.scenario
            && !spec.matches_query(sc)
        {
            continue;
        }
        if let Some(ref flt) = cfg.positional_filter
            && !spec.matches_query(flt)
        {
            continue;
        }
        if let Some(peers) = cfg.peers_filter
            && spec.peer_count != peers
        {
            continue;
        }
        selected.push(spec);
    }

    if selected.is_empty() {
        return Err(format!(
            "no scenarios matched selection (mode={}, suite={:?}, scenario={:?}, filter={:?}, peers={:?})",
            cfg.mode.name(),
            cfg.suite,
            cfg.scenario,
            cfg.positional_filter,
            cfg.peers_filter
        ));
    }

    Ok(selected)
}

pub fn run_suite(cfg: RunnerConfig) -> ExitCode {
    let selected = match select_scenarios(&cfg) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("[FAIL] {err}");
            return ExitCode::FAILURE;
        }
    };

    if cfg.mode == ExecutionMode::Process
        && let Err(err) = ensure_process_binaries()
    {
        eprintln!("[FAIL] Failed to prepare binaries for process mode: {err}");
        return ExitCode::FAILURE;
    }

    let git_revision = detect_git_revision();
    let run_id = generate_run_id(cfg.mode, cfg.seed);
    let save_artifacts = cfg.save_artifacts || cfg.mode == ExecutionMode::Process;
    let run_dir = if save_artifacts {
        let dir = cfg.artifacts_root.join(&run_id);
        if let Err(err) = fs::create_dir_all(&dir) {
            eprintln!(
                "[FAIL] Failed to create artifact directory {}: {err}",
                dir.display()
            );
            return ExitCode::FAILURE;
        }
        Some(dir)
    } else {
        None
    };

    let tolerances = ToleranceConfig::default();

    if let Some(ref dir) = run_dir {
        let config_artifact = RunConfigArtifact {
            run_id: run_id.clone(),
            git_revision: git_revision.clone(),
            mode: cfg.mode,
            suite: cfg.suite.clone(),
            scenario: cfg.scenario.clone(),
            filter: cfg.positional_filter.clone(),
            peers_filter: cfg.peers_filter,
            profile: cfg.profile,
            impairment: cfg.impairment,
            seed: cfg.seed,
            repeat: cfg.repeat,
            duration_secs: cfg.duration_secs,
            tick_rate_hz: cfg.tick_rate_hz,
            tolerances: tolerances.clone(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&config_artifact) {
            let _ = fs::write(dir.join("config.json"), bytes);
        }
    }

    println!("=== SR2 P2P WebRTC Harness ===");
    println!(
        "run_id={run_id} | rev={git_revision} | mode={} | tick_rate={}Hz | profile={} ({}) | seed={} | repeat={}",
        cfg.mode.name(),
        cfg.tick_rate_hz,
        cfg.profile.name(),
        cfg.impairment.name(),
        cfg.seed,
        cfg.repeat,
    );
    if let Some(ref dir) = run_dir {
        println!("artifacts={}", dir.display());
    }

    let suite_start = Instant::now();
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut outcomes = Vec::new();

    for iter in 0..cfg.repeat {
        let iter_seed = cfg.seed.wrapping_add(iter as u64);
        let iter_run_id = if cfg.repeat > 1 {
            format!("{run_id}-r{:02}", iter + 1)
        } else {
            run_id.clone()
        };

        for spec in &selected {
            if spec.requires_process_mode && cfg.mode != ExecutionMode::Process {
                skipped += 1;
                let outcome = ScenarioOutcome {
                    id: spec.id.to_string(),
                    name: spec.name.to_string(),
                    suite: spec.suite,
                    mode: cfg.mode,
                    peers_expected: spec.peer_count,
                    status: ScenarioStatus::Skip,
                    duration_secs: 0.0,
                    summary: "requires --mode process".to_string(),
                    error: None,
                    artifact_dir: None,
                    room_structure: None,
                    replication: None,
                    determinism: None,
                    windows: Vec::new(),
                    hash_checks: Default::default(),
                    extra: serde_json::Value::Null,
                };
                println!("[SKIP] {} {} — requires --mode process", spec.id, spec.name);
                outcomes.push(outcome);
                continue;
            }

            let ctx = ScenarioContext {
                mode: cfg.mode,
                tick_rate_hz: cfg.tick_rate_hz,
                seed: iter_seed,
                profile: cfg.profile,
                impairment: cfg.impairment,
                duration_secs: cfg.duration_secs,
                run_id: iter_run_id.clone(),
                artifact_dir: run_dir.clone(),
                tolerances: tolerances.clone(),
            };

            let outcome = (spec.run)(&ctx);
            match outcome.status {
                ScenarioStatus::Pass => {
                    passed += 1;
                    println!(
                        "[PASS] {} {} ({:.2}s) — {}",
                        outcome.id, outcome.name, outcome.duration_secs, outcome.summary
                    );
                }
                ScenarioStatus::Fail => {
                    failed += 1;
                    eprintln!(
                        "[FAIL] {} {} ({:.2}s) — {}",
                        outcome.id,
                        outcome.name,
                        outcome.duration_secs,
                        outcome.error.as_deref().unwrap_or("unknown failure")
                    );
                }
                ScenarioStatus::Skip => {
                    skipped += 1;
                    println!(
                        "[SKIP] {} {} ({:.2}s) — {}",
                        outcome.id, outcome.name, outcome.duration_secs, outcome.summary
                    );
                }
            }
            outcomes.push(outcome);
        }
    }

    let total_duration_secs = suite_start.elapsed().as_secs_f64();
    if let Some(ref dir) = run_dir {
        let report = RunReportArtifact {
            run_id: run_id.clone(),
            git_revision,
            mode: cfg.mode,
            total_duration_secs,
            passed,
            failed,
            skipped,
            outcomes,
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&report) {
            let _ = fs::write(dir.join("report.json"), bytes);
        }
        println!("Report saved: {}/report.json", dir.display());
    }

    println!(
        "=== Summary: {passed} passed, {failed} failed, {skipped} skipped ({total_duration_secs:.2}s total) ==="
    );

    if failed > 0 || passed == 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
