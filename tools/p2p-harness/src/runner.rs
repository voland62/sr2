use std::collections::BTreeMap;
use std::env;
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
use crate::state_diff::DistributionStats;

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
pub struct GitRevisionMetadata {
    pub short_sha: String,
    pub full_sha: String,
    pub dirty: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunConfigArtifact {
    pub run_id: String,
    pub timestamp_utc_secs: u64,
    pub git_revision: String,
    pub git: GitRevisionMetadata,
    pub command_args: Vec<String>,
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

/// Aggregated statistics across `--repeat` iterations for a single scenario (or variant).
/// Includes partial observations from failed/aborted iterations while explicitly tracking
/// `completed_runs` vs `aborted_runs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepeatAggregateEntry {
    pub runs: usize,
    pub completed_runs: usize,
    pub aborted_runs: usize,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    pub room_structure_passed: usize,
    pub replication_passed: usize,
    pub determinism_passed: usize,
    pub max_pos_err_m: DistributionStats,
    pub max_vel_err_mps: DistributionStats,
    pub max_yaw_err_rad: DistributionStats,
    pub max_tick_lag_ticks: DistributionStats,
    pub min_snapshot_coverage: DistributionStats,
    pub exact_diff_ticks: DistributionStats,
    pub hash_checks_sent_total: u64,
    pub hash_checks_expected_total: u64,
    pub hash_checks_received_total: u64,
    pub hash_checks_matched_total: u64,
    pub hash_checks_equal_total: u64,
    pub hash_checks_mismatched_total: u64,
    pub hash_checks_duplicated_total: u64,
    pub hash_checks_expired_total: u64,
    pub hash_checks_wrong_host_total: u64,
    pub hash_checks_stale_epoch_total: u64,
    pub hash_checks_skipped_total: u64,
    pub overall_match_rate: Option<f64>,
    pub overall_coverage: Option<f64>,
    pub overall_matched_ratio_of_received: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunReportArtifact {
    pub run_id: String,
    pub timestamp_utc_secs: u64,
    pub git_revision: String,
    pub git: GitRevisionMetadata,
    pub mode: ExecutionMode,
    pub seed: u64,
    pub repeat: usize,
    pub tolerances: ToleranceConfig,
    pub total_duration_secs: f64,
    pub passed: usize,
    pub failed: usize,
    pub skipped: usize,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub repeat_summary: BTreeMap<String, RepeatAggregateEntry>,
    pub outcomes: Vec<ScenarioOutcome>,
}

fn detect_git_metadata() -> GitRevisionMetadata {
    let short_sha = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    let full_sha = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    let dirty = Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| !String::from_utf8_lossy(&o.stdout).trim().is_empty());

    GitRevisionMetadata {
        short_sha,
        full_sha,
        dirty,
    }
}

fn generate_run_id(mode: ExecutionMode, seed: u64, ts: u64) -> String {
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
            // Default per manifest Task 1.5.12:
            // - `in-process`: fast legacy quick checks
            // - `process`: full local STATE + NET matrix with matrix peer counts
            if cfg.mode == ExecutionMode::InProcess && spec.suite != ScenarioSuite::Legacy {
                continue;
            }
            if cfg.mode == ExecutionMode::Process
                && !matches!(spec.suite, ScenarioSuite::State | ScenarioSuite::Net)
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

fn aggregate_repeat_summary(outcomes: &[ScenarioOutcome]) -> BTreeMap<String, RepeatAggregateEntry> {
    let mut grouped: BTreeMap<String, Vec<&ScenarioOutcome>> = BTreeMap::new();
    for o in outcomes {
        grouped
            .entry(format!("{} {}", o.id, o.name))
            .or_default()
            .push(o);
    }

    let mut summary = BTreeMap::new();
    for (key, group) in grouped {
        let mut completed_runs = 0usize;
        let mut aborted_runs = 0usize;
        let mut passed = 0usize;
        let mut failed = 0usize;
        let mut skipped = 0usize;
        let mut room_structure_passed = 0usize;
        let mut replication_passed = 0usize;
        let mut determinism_passed = 0usize;

        let mut max_pos_samples = Vec::new();
        let mut max_vel_samples = Vec::new();
        let mut max_yaw_samples = Vec::new();
        let mut max_lag_samples = Vec::new();
        let mut min_cov_samples = Vec::new();
        let mut exact_diff_samples = Vec::new();

        let mut hc_sent = 0u64;
        let mut hc_expected = 0u64;
        let mut hc_recv = 0u64;
        let mut hc_matched = 0u64;
        let mut hc_eq = 0u64;
        let mut hc_neq = 0u64;
        let mut hc_dup = 0u64;
        let mut hc_exp = 0u64;
        let mut hc_wrong_host = 0u64;
        let mut hc_stale_epoch = 0u64;
        let mut hc_skipped = 0u64;

        for o in &group {
            let is_aborted = o
                .extra
                .get("aborted")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or_else(|| o.status == ScenarioStatus::Fail && o.room_structure.is_none());
            if is_aborted {
                aborted_runs += 1;
            } else if o.status != ScenarioStatus::Skip {
                completed_runs += 1;
            }
            match o.status {
                ScenarioStatus::Pass => passed += 1,
                ScenarioStatus::Fail => failed += 1,
                ScenarioStatus::Skip => skipped += 1,
            }
            if o.room_structure.as_ref().is_some_and(|v| v.passed) {
                room_structure_passed += 1;
            }
            if o.replication.as_ref().is_some_and(|v| v.passed) {
                replication_passed += 1;
            }
            if o.determinism
                .as_ref()
                .is_some_and(|v| v.evaluated && v.passed == Some(true))
            {
                determinism_passed += 1;
            }

            if !o.windows.is_empty() {
                if let Some(m) = o
                    .windows
                    .iter()
                    .filter_map(|w| w.pos_err_xz_m.max)
                    .reduce(f64::max)
                {
                    max_pos_samples.push(m);
                }
                if let Some(m) = o
                    .windows
                    .iter()
                    .filter_map(|w| w.vel_err_xz_mps.max)
                    .reduce(f64::max)
                {
                    max_vel_samples.push(m);
                }
                if let Some(m) = o
                    .windows
                    .iter()
                    .filter_map(|w| w.yaw_err_rad.max)
                    .reduce(f64::max)
                {
                    max_yaw_samples.push(m);
                }
                if let Some(m) = o
                    .windows
                    .iter()
                    .filter_map(|w| w.tick_lag_ticks.max)
                    .reduce(f64::max)
                {
                    max_lag_samples.push(m);
                }
                if let Some(m) = o
                    .windows
                    .iter()
                    .filter_map(|w| w.snapshot_coverage)
                    .reduce(f64::min)
                {
                    min_cov_samples.push(m);
                }
                let exact_sum: usize = o.windows.iter().map(|w| w.exact_diff_ticks).sum();
                exact_diff_samples.push(exact_sum as f64);
            }

            for rep in o.hash_checks.values() {
                hc_sent += rep.sent;
                hc_expected += rep.expected_checks;
                hc_recv += rep.received;
                hc_matched += rep.matched_tick;
                hc_eq += rep.equal;
                hc_neq += rep.mismatched;
                hc_dup += rep.duplicated;
                hc_exp += rep.expired;
                hc_wrong_host += rep.ignored_wrong_host;
                hc_stale_epoch += rep.ignored_stale_epoch;
                hc_skipped += rep.skipped_tick_mismatch;
            }
        }

        let overall_match_rate = if hc_matched > 0 {
            Some(hc_eq as f64 / hc_matched as f64)
        } else {
            None
        };
        let overall_coverage = if hc_expected > 0 {
            Some(hc_matched as f64 / hc_expected as f64)
        } else {
            None
        };
        let overall_matched_ratio_of_received = if hc_recv > 0 {
            Some(hc_matched as f64 / hc_recv as f64)
        } else {
            None
        };

        summary.insert(
            key,
            RepeatAggregateEntry {
                runs: group.len(),
                completed_runs,
                aborted_runs,
                passed,
                failed,
                skipped,
                room_structure_passed,
                replication_passed,
                determinism_passed,
                max_pos_err_m: DistributionStats::from_samples(&max_pos_samples, "m"),
                max_vel_err_mps: DistributionStats::from_samples(&max_vel_samples, "m/s"),
                max_yaw_err_rad: DistributionStats::from_samples(&max_yaw_samples, "rad"),
                max_tick_lag_ticks: DistributionStats::from_samples(&max_lag_samples, "ticks"),
                min_snapshot_coverage: DistributionStats::from_samples(&min_cov_samples, "ratio"),
                exact_diff_ticks: DistributionStats::from_samples(&exact_diff_samples, "ticks"),
                hash_checks_sent_total: hc_sent,
                hash_checks_expected_total: hc_expected,
                hash_checks_received_total: hc_recv,
                hash_checks_matched_total: hc_matched,
                hash_checks_equal_total: hc_eq,
                hash_checks_mismatched_total: hc_neq,
                hash_checks_duplicated_total: hc_dup,
                hash_checks_expired_total: hc_exp,
                hash_checks_wrong_host_total: hc_wrong_host,
                hash_checks_stale_epoch_total: hc_stale_epoch,
                hash_checks_skipped_total: hc_skipped,
                overall_match_rate,
                overall_coverage,
                overall_matched_ratio_of_received,
            },
        );
    }

    summary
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

    let git = detect_git_metadata();
    let git_revision = if git.dirty {
        format!("{}-dirty", git.short_sha)
    } else {
        git.short_sha.clone()
    };
    let timestamp_utc_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let run_id = generate_run_id(cfg.mode, cfg.seed, timestamp_utc_secs);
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
            timestamp_utc_secs,
            git_revision: git_revision.clone(),
            git: git.clone(),
            command_args: env::args().collect(),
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
        let iteration = iter + 1;
        let iter_seed = cfg.seed.wrapping_add(iter as u64);
        let iter_run_id = if cfg.repeat > 1 {
            format!("{run_id}-r{iteration:02}")
        } else {
            run_id.clone()
        };
        // Isolate per-iteration artifact directories so `--repeat` never overwrites prior runs.
        let iter_artifact_dir = run_dir.as_ref().map(|d| {
            if cfg.repeat > 1 {
                d.join(format!("iter-{iteration:02}"))
            } else {
                d.clone()
            }
        });
        if let Some(ref idir) = iter_artifact_dir
            && let Err(err) = fs::create_dir_all(idir)
        {
            eprintln!(
                "[FAIL] Failed to create iteration dir {}: {err}",
                idir.display()
            );
            return ExitCode::FAILURE;
        }

        for spec in &selected {
            if spec.requires_process_mode && cfg.mode != ExecutionMode::Process {
                skipped += 1;
                let outcome = ScenarioOutcome {
                    id: spec.id.to_string(),
                    name: spec.name.to_string(),
                    suite: spec.suite,
                    mode: cfg.mode,
                    iteration,
                    seed: iter_seed,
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
                iteration,
                profile: cfg.profile,
                impairment: cfg.impairment,
                duration_secs: cfg.duration_secs,
                run_id: iter_run_id.clone(),
                artifact_dir: iter_artifact_dir.clone(),
                tolerances: tolerances.clone(),
            };

            let iter_tag = if cfg.repeat > 1 {
                format!("[{iteration:02}/{}] ", cfg.repeat)
            } else {
                String::new()
            };

            let outcome = (spec.run)(&ctx);
            match outcome.status {
                ScenarioStatus::Pass => {
                    passed += 1;
                    println!(
                        "{iter_tag}[PASS] {} {} ({:.2}s) — {}",
                        outcome.id, outcome.name, outcome.duration_secs, outcome.summary
                    );
                }
                ScenarioStatus::Fail => {
                    failed += 1;
                    eprintln!(
                        "{iter_tag}[FAIL] {} {} ({:.2}s) — {}",
                        outcome.id,
                        outcome.name,
                        outcome.duration_secs,
                        outcome.error.as_deref().unwrap_or("unknown failure")
                    );
                }
                ScenarioStatus::Skip => {
                    skipped += 1;
                    println!(
                        "{iter_tag}[SKIP] {} {} ({:.2}s) — {}",
                        outcome.id, outcome.name, outcome.duration_secs, outcome.summary
                    );
                }
            }
            outcomes.push(outcome);
        }
    }

    let repeat_summary = aggregate_repeat_summary(&outcomes);
    let total_duration_secs = suite_start.elapsed().as_secs_f64();

    if cfg.repeat > 1 {
        println!("=== Repeat Aggregate Summary ===");
        for (name, agg) in &repeat_summary {
            println!(
                "  {name}: pass={}/{} (completed={}, aborted={}), struct={}/{}, repl={}/{}, det={}/{}, max_pos_err_max={:?}m, min_cov_p50={:?}, hc(sent={}, exp={}, recv={}, matched={}, eq={}, neq={}, cov={:?}, match_rate={:?})",
                agg.passed,
                agg.runs,
                agg.completed_runs,
                agg.aborted_runs,
                agg.room_structure_passed,
                agg.runs,
                agg.replication_passed,
                agg.runs,
                agg.determinism_passed,
                agg.runs,
                agg.max_pos_err_m.max,
                agg.min_snapshot_coverage.p50,
                agg.hash_checks_sent_total,
                agg.hash_checks_expected_total,
                agg.hash_checks_received_total,
                agg.hash_checks_matched_total,
                agg.hash_checks_equal_total,
                agg.hash_checks_mismatched_total,
                agg.overall_coverage,
                agg.overall_match_rate,
            );
        }
    }

    if let Some(ref dir) = run_dir {
        let report = RunReportArtifact {
            run_id: run_id.clone(),
            timestamp_utc_secs,
            git_revision,
            git,
            mode: cfg.mode,
            seed: cfg.seed,
            repeat: cfg.repeat,
            tolerances,
            total_duration_secs,
            passed,
            failed,
            skipped,
            repeat_summary,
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
