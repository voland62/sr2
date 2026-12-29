#[cfg(feature = "net-reference")]
#[allow(dead_code)]
mod assertions;
#[cfg(feature = "net-reference")]
mod bot;
#[cfg(feature = "net-reference")]
#[allow(dead_code)]
mod cluster;
#[cfg(feature = "net-lightyear")]
mod lightyear_net_suite;
#[cfg(feature = "net-lightyear")]
mod lightyear_suite;
#[cfg(any(feature = "net-lightyear", feature = "net-reference"))]
mod measure;
#[allow(dead_code)]
mod network_profile;
#[cfg(feature = "net-reference")]
#[allow(dead_code)]
mod observer;
#[cfg(feature = "net-reference")]
mod peer;
#[cfg(feature = "net-reference")]
mod runner;
#[cfg(feature = "net-reference")]
#[allow(dead_code)]
mod scenarios;
#[cfg(feature = "net-reference")]
#[allow(dead_code)]
mod state_diff;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use sr2_protocol::session::SyncMode;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderChoice {
    Reference,
    Lightyear,
}

impl ProviderChoice {
    fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "reference" | "ref" => Ok(Self::Reference),
            "lightyear" | "ly" => Ok(Self::Lightyear),
            other => Err(format!(
                "unknown --provider '{other}' (expected: reference, lightyear)"
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModeChoice {
    InProcess,
    Process,
}

impl ModeChoice {
    fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "in-process" | "inprocess" | "fast" => Ok(Self::InProcess),
            "process" | "proc" | "multi-process" => Ok(Self::Process),
            other => Err(format!(
                "unknown --mode '{other}' (expected: in-process, process)"
            )),
        }
    }
}

fn parse_sync_mode(s: &str) -> Result<SyncMode, String> {
    match s.trim().to_ascii_lowercase().as_str() {
        "state-sync" | "statesync" => Ok(SyncMode::StateSync),
        "lockstep" => Ok(SyncMode::Lockstep),
        "rollback" => Ok(SyncMode::Rollback),
        other => Err(format!(
            "unknown --sync '{other}' (expected: state-sync, lockstep, rollback)"
        )),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    #[cfg(any(feature = "net-lightyear", feature = "net-reference"))]
    if args.first().is_some_and(|a| a == "measure-peer") {
        return match measure::run(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(reason) => {
                eprintln!("measurement peer: {reason}");
                ExitCode::FAILURE
            }
        };
    }
    if args.windows(2).any(|pair| pair == ["--suite", "bench"]) {
        #[cfg(all(feature = "net-lightyear", unix))]
        {
            use std::os::unix::process::CommandExt;
            let err = std::process::Command::new("node")
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/bench-network.mjs"))
                .args(&args)
                .env("SR2_MEASURE_HARNESS", env::current_exe().expect("current harness"))
                .exec();
            eprintln!("cannot launch benchmark controller: {err}");
        }
        #[cfg(not(all(feature = "net-lightyear", unix)))]
        eprintln!("benchmark suite requires the native Unix net-lightyear harness");
        return ExitCode::FAILURE;
    }
    if args.is_empty() {
        return run_default_suite();
    }

    match args[0].as_str() {
        "-h" | "--help" | "help" => {
            print_usage();
            ExitCode::SUCCESS
        }
        "bot" => run_bot_subcommand(&args[1..]),
        "peer" => run_peer_subcommand(&args[1..]),
        "lightyear-peer" => run_lightyear_peer_subcommand(&args[1..]),
        "lightyear-dyn-peer" => run_lightyear_dyn_peer_subcommand(&args[1..]),
        "suite" => parse_and_run_suite(&args[1..]),
        _ => parse_and_run_suite(&args),
    }
}

fn run_default_suite() -> ExitCode {
    #[cfg(feature = "net-reference")]
    {
        runner::run_suite(runner::RunnerConfig::default())
    }
    #[cfg(not(feature = "net-reference"))]
    {
        eprintln!(
            "Default provider 'reference' is not compiled in (enable feature 'net-reference' or pass --provider lightyear)."
        );
        ExitCode::FAILURE
    }
}

fn run_bot_subcommand(args: &[String]) -> ExitCode {
    #[cfg(feature = "net-reference")]
    {
        bot::run_bot(args)
    }
    #[cfg(not(feature = "net-reference"))]
    {
        let _ = args;
        eprintln!("'bot' subcommand requires feature 'net-reference'.");
        ExitCode::FAILURE
    }
}

fn run_peer_subcommand(args: &[String]) -> ExitCode {
    #[cfg(feature = "net-reference")]
    {
        peer::run_peer(args)
    }
    #[cfg(not(feature = "net-reference"))]
    {
        let _ = args;
        eprintln!("'peer' subcommand requires feature 'net-reference'.");
        ExitCode::FAILURE
    }
}

fn run_lightyear_peer_subcommand(args: &[String]) -> ExitCode {
    #[cfg(feature = "net-lightyear")]
    {
        lightyear_suite::run_lightyear_peer(args)
    }
    #[cfg(not(feature = "net-lightyear"))]
    {
        let _ = args;
        eprintln!("'lightyear-peer' subcommand requires feature 'net-lightyear'.");
        ExitCode::FAILURE
    }
}

fn run_lightyear_dyn_peer_subcommand(args: &[String]) -> ExitCode {
    #[cfg(feature = "net-lightyear")]
    {
        lightyear_net_suite::run_lightyear_dyn_peer(args)
    }
    #[cfg(not(feature = "net-lightyear"))]
    {
        let _ = args;
        eprintln!("'lightyear-dyn-peer' subcommand requires feature 'net-lightyear'.");
        ExitCode::FAILURE
    }
}

fn parse_and_run_suite(args: &[String]) -> ExitCode {
    let mut provider = ProviderChoice::Reference;
    let mut sync_override: Option<SyncMode> = None;
    let mut mode_override: Option<ModeChoice> = None;
    let mut input_delay_override: Option<u16> = None;
    let mut prediction_window_override: Option<u16> = None;
    let mut suite_opt: Option<String> = None;
    let mut scenario_opt: Option<String> = None;
    let mut positional_opt: Option<String> = None;
    let mut seed: u64 = 0x5EED_1601;
    let mut repeat: usize = 1;
    let mut tick_rate_hz: u32 = 15;
    let mut artifacts_root = PathBuf::from("target/test-artifacts/p2p");
    let mut save_artifacts = false;
    let mut list_only = false;
    let mut reference_only_flags_used: Vec<&'static str> = Vec::new();

    // Collect passthrough arguments for the reference runner when provider == Reference.
    let mut ref_args: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            "--provider" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --provider");
                    return ExitCode::FAILURE;
                };
                match ProviderChoice::parse(val) {
                    Ok(p) => provider = p,
                    Err(e) => {
                        eprintln!("{e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--sync" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --sync");
                    return ExitCode::FAILURE;
                };
                match parse_sync_mode(val) {
                    Ok(m) => sync_override = Some(m),
                    Err(e) => {
                        eprintln!("{e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--input-delay" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --input-delay");
                    return ExitCode::FAILURE;
                };
                match val.parse::<u16>() {
                    Ok(n) => input_delay_override = Some(n),
                    Err(_) => {
                        eprintln!("Invalid value for --input-delay: {val}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--prediction-window" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --prediction-window");
                    return ExitCode::FAILURE;
                };
                match val.parse::<u16>() {
                    Ok(n) => prediction_window_override = Some(n),
                    Err(_) => {
                        eprintln!("Invalid value for --prediction-window: {val}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--mode" => {
                ref_args.push(args[i].clone());
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --mode");
                    return ExitCode::FAILURE;
                };
                match ModeChoice::parse(val) {
                    Ok(m) => mode_override = Some(m),
                    Err(e) => {
                        eprintln!("{e}");
                        return ExitCode::FAILURE;
                    }
                }
                ref_args.push(val.clone());
            }
            "--list" => {
                list_only = true;
                ref_args.push(args[i].clone());
            }
            "--scenario" => {
                ref_args.push(args[i].clone());
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --scenario");
                    return ExitCode::FAILURE;
                };
                scenario_opt = Some(val.clone());
                ref_args.push(val.clone());
            }
            "--seed" => {
                ref_args.push(args[i].clone());
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --seed");
                    return ExitCode::FAILURE;
                };
                match val.parse::<u64>() {
                    Ok(s) => seed = s,
                    Err(_) => {
                        eprintln!("Invalid value for --seed: {val}");
                        return ExitCode::FAILURE;
                    }
                }
                ref_args.push(val.clone());
            }
            "--repeat" => {
                ref_args.push(args[i].clone());
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --repeat");
                    return ExitCode::FAILURE;
                };
                match val.parse::<usize>() {
                    Ok(r) if r >= 1 => repeat = r,
                    _ => {
                        eprintln!("Invalid value for --repeat: {val}");
                        return ExitCode::FAILURE;
                    }
                }
                ref_args.push(val.clone());
            }
            "--tick-rate" => {
                ref_args.push(args[i].clone());
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --tick-rate");
                    return ExitCode::FAILURE;
                };
                match val.parse::<u32>() {
                    Ok(hz) if hz >= 1 => tick_rate_hz = hz,
                    _ => {
                        eprintln!("Invalid value for --tick-rate: {val}");
                        return ExitCode::FAILURE;
                    }
                }
                ref_args.push(val.clone());
            }
            "--artifacts-dir" => {
                ref_args.push(args[i].clone());
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --artifacts-dir");
                    return ExitCode::FAILURE;
                };
                artifacts_root = PathBuf::from(val);
                save_artifacts = true;
                ref_args.push(val.clone());
            }
            "--save-artifacts" => {
                save_artifacts = true;
                ref_args.push(args[i].clone());
            }
            "--suite" => {
                ref_args.push(args[i].clone());
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --suite");
                    return ExitCode::FAILURE;
                };
                suite_opt = Some(val.clone());
                ref_args.push(val.clone());
            }
            // Reference-specific value-taking flags must consume their argument cleanly so
            // their values are never misparsed as positional scenario filters.
            flag @ ("--peers" | "--profile" | "--impairment" | "--duration") => {
                let flag_name: &'static str = match flag {
                    "--peers" => "--peers",
                    "--profile" => "--profile",
                    "--impairment" => "--impairment",
                    "--duration" => "--duration",
                    _ => unreachable!(),
                };
                reference_only_flags_used.push(flag_name);
                ref_args.push(args[i].clone());
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for {flag_name}");
                    return ExitCode::FAILURE;
                };
                ref_args.push(val.clone());
            }
            other if other.starts_with('-') => {
                eprintln!("Unknown option: {other}");
                print_usage();
                return ExitCode::FAILURE;
            }
            positional => {
                if positional_opt.is_some() {
                    eprintln!("Unexpected extra positional argument: {positional}");
                    return ExitCode::FAILURE;
                }
                positional_opt = Some(positional.to_string());
                ref_args.push(positional.to_string());
            }
        }
        i += 1;
    }

    // Strict upfront validation of provider + sync mode + execution mode compatibility
    // (no silent fallback or ignored options).
    match provider {
        ProviderChoice::Reference => {
            if let Some(mode) = sync_override
                && mode != SyncMode::StateSync
            {
                eprintln!(
                    "Unsupported combination: --provider reference only supports --sync state-sync (got {:?})",
                    mode
                );
                return ExitCode::FAILURE;
            }
            if input_delay_override.is_some() {
                eprintln!("Unsupported option for --provider reference: --input-delay");
                return ExitCode::FAILURE;
            }
            if prediction_window_override.is_some() {
                eprintln!("Unsupported option for --provider reference: --prediction-window");
                return ExitCode::FAILURE;
            }
            run_reference_suite(&ref_args)
        }
        ProviderChoice::Lightyear => {
            let sync_mode = sync_override.unwrap_or(SyncMode::Rollback);
            if sync_mode == SyncMode::StateSync {
                eprintln!(
                    "Unsupported combination: --provider lightyear does not support --sync state-sync (use rollback or lockstep)"
                );
                return ExitCode::FAILURE;
            }
            let prediction_window_ticks = prediction_window_override.unwrap_or(match sync_mode {
                SyncMode::Lockstep => 0,
                SyncMode::Rollback | SyncMode::StateSync => 8,
            });
            if sync_mode == SyncMode::Lockstep && prediction_window_ticks != 0 {
                eprintln!(
                    "Unsupported combination: --provider lightyear --sync lockstep requires --prediction-window 0 (got {prediction_window_ticks})"
                );
                return ExitCode::FAILURE;
            }
            if sync_mode == SyncMode::Rollback && prediction_window_ticks == 0 {
                eprintln!(
                    "Unsupported combination: --provider lightyear --sync rollback requires --prediction-window >= 1 (got 0)"
                );
                return ExitCode::FAILURE;
            }
            if mode_override == Some(ModeChoice::InProcess) {
                eprintln!(
                    "Unsupported combination: --provider lightyear runs independent OS processes only (use --mode process or omit --mode)"
                );
                return ExitCode::FAILURE;
            }
            if !reference_only_flags_used.is_empty() {
                eprintln!(
                    "Unsupported option(s) for --provider lightyear: {}",
                    reference_only_flags_used.join(", ")
                );
                return ExitCode::FAILURE;
            }
            let suite_is_net = match suite_opt.as_deref() {
                None => false,
                Some(s) if s.eq_ignore_ascii_case("net") => true,
                Some(other) => {
                    eprintln!(
                        "Unsupported --suite '{other}' for --provider lightyear (expected: net or omit --suite)"
                    );
                    return ExitCode::FAILURE;
                }
            };
            if list_only {
                if suite_is_net {
                    #[cfg(feature = "net-lightyear")]
                    {
                        lightyear_net_suite::print_net_scenarios_list(sync_mode);
                        return ExitCode::SUCCESS;
                    }
                    #[cfg(not(feature = "net-lightyear"))]
                    {
                        eprintln!(
                            "Provider 'lightyear' is not compiled in. Rebuild with `--features net-lightyear`."
                        );
                        return ExitCode::FAILURE;
                    }
                }
                match sync_mode {
                    SyncMode::Lockstep => {
                        println!(
                            "STATE-05       lightyear-lockstep-state05               peers=2 — 2-process strict Lockstep collision, separation, delayed B->A order, pause & bit-exact hashes"
                        );
                        println!(
                            "STATE-13       lightyear-lockstep-state13-neg           peers=2 — 2-process strict Lockstep divergence injection negative control"
                        );
                        println!(
                            "LOCKSTEP-LOSS  lightyear-lockstep-burst-reorder-dup     peers=2 — 2-process strict Lockstep burst loss (>redundancy), reorder, duplicates & NACK repair"
                        );
                        println!(
                            "SEAM-02        lightyear-incompatible-config            peers=2 — 2-process ch1 config mismatch rejected before P2PStart"
                        );
                        println!(
                            "SESSION-01     session-01-lifecycle                     peers=2 — sr2_session_contract::Case::lifecycle on live Lockstep pair"
                        );
                        println!(
                            "SESSION-02     session-02-move-order                    peers=2 — sr2_session_contract::Case::move_order on live Lockstep pair"
                        );
                    }
                    SyncMode::Rollback | SyncMode::StateSync => {
                        println!(
                            "STATE-05       lightyear-rollback-state05               peers=2 — 2-process Rollback head-on collision, separation, delayed B->A order & bit-exact confirmed hashes"
                        );
                        println!(
                            "STATE-13       lightyear-rollback-state13-neg           peers=2 — 2-process Rollback divergence injection negative control"
                        );
                        println!(
                            "ROLLBACK-01    lightyear-rollback01                     peers=2 — 2-process Rollback misprediction, restore, replay & golden Lockstep parity"
                        );
                        println!(
                            "ROLLBACK-01-NEG lightyear-rollback01-neg-control        peers=2 — 2-process Rollback post-restore velocity corruption negative control"
                        );
                        println!(
                            "ROLLBACK-WINDOW lightyear-rollback-window-exceeded      peers=2 — 2-process Rollback >W pause & lossless recovery"
                        );
                        println!(
                            "ROLLBACK-LOSS  lightyear-rollback-burst-reorder-dup     peers=2 — 2-process Rollback burst loss, reorder, duplicates & NACK repair"
                        );
                        println!(
                            "SEAM-01        lightyear-seam-collision                 peers=2 — 2-process ch0/ch1 handshake, bidirectional movement & Avian collision"
                        );
                        println!(
                            "SEAM-02        lightyear-incompatible-config            peers=2 — 2-process ch1 config mismatch rejected before P2PStart"
                        );
                        println!(
                            "SESSION-01     session-01-lifecycle                     peers=2 — sr2_session_contract::Case::lifecycle on live Lightyear+Avian pair"
                        );
                        println!(
                            "SESSION-02     session-02-move-order                    peers=2 — sr2_session_contract::Case::move_order on live Lightyear+Avian pair"
                        );
                        println!(
                            "SESSION-03     session-03-confirmation                  peers=2 — sr2_session_contract::Case::confirmation on live Lightyear+Avian pair"
                        );
                    }
                }
                return ExitCode::SUCCESS;
            }
            #[cfg(feature = "net-lightyear")]
            {
                let opts = lightyear_suite::LightyearSuiteOptions {
                    sync_mode,
                    scenario_filter: scenario_opt.or(positional_opt),
                    tick_rate_hz,
                    input_delay_ticks: input_delay_override.unwrap_or(1),
                    prediction_window_ticks,
                    seed,
                    repeat,
                    save_artifacts,
                    artifacts_root,
                };
                if suite_is_net {
                    lightyear_net_suite::run_lightyear_net_suite(opts)
                } else {
                    lightyear_suite::run_lightyear_suite(opts)
                }
            }
            #[cfg(not(feature = "net-lightyear"))]
            {
                let _ = (
                    suite_is_net,
                    scenario_opt,
                    positional_opt,
                    seed,
                    repeat,
                    tick_rate_hz,
                    input_delay_override,
                    prediction_window_ticks,
                    save_artifacts,
                    artifacts_root,
                );
                eprintln!(
                    "Provider 'lightyear' is not compiled in. Rebuild with `--features net-lightyear`."
                );
                ExitCode::FAILURE
            }
        }
    }
}

#[cfg(feature = "net-reference")]
fn run_reference_suite(args: &[String]) -> ExitCode {
    use crate::cluster::ExecutionMode;
    use crate::network_profile::{ImpairmentMode, NetworkProfile};
    use crate::runner::RunnerConfig;

    let mut cfg = RunnerConfig::default();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "--list" => {
                for spec in scenarios::all_scenarios() {
                    println!(
                        "{:<10} {:<44} suite={:<6} peers={} — {}",
                        spec.id,
                        spec.name,
                        spec.suite.name(),
                        spec.peer_count,
                        spec.description
                    );
                }
                return ExitCode::SUCCESS;
            }
            "--mode" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --mode");
                    return ExitCode::FAILURE;
                };
                match ExecutionMode::parse(val) {
                    Ok(m) => cfg.mode = m,
                    Err(e) => {
                        eprintln!("{e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--suite" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --suite");
                    return ExitCode::FAILURE;
                };
                cfg.suite = Some(val.clone());
            }
            "--scenario" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --scenario");
                    return ExitCode::FAILURE;
                };
                cfg.scenario = Some(val.clone());
            }
            "--peers" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --peers");
                    return ExitCode::FAILURE;
                };
                match val.parse::<usize>() {
                    Ok(n) if n >= 1 => cfg.peers_filter = Some(n),
                    _ => {
                        eprintln!("Invalid value for --peers: {val}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--profile" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --profile");
                    return ExitCode::FAILURE;
                };
                match NetworkProfile::parse(val) {
                    Ok(p) => cfg.profile = p,
                    Err(e) => {
                        eprintln!("{e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--impairment" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --impairment");
                    return ExitCode::FAILURE;
                };
                match ImpairmentMode::parse(val) {
                    Ok(m) => cfg.impairment = m,
                    Err(e) => {
                        eprintln!("{e}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--seed" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --seed");
                    return ExitCode::FAILURE;
                };
                match val.parse::<u64>() {
                    Ok(s) => cfg.seed = s,
                    Err(_) => {
                        eprintln!("Invalid value for --seed: {val}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--repeat" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --repeat");
                    return ExitCode::FAILURE;
                };
                match val.parse::<usize>() {
                    Ok(r) if r >= 1 => cfg.repeat = r,
                    _ => {
                        eprintln!("Invalid value for --repeat: {val}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--duration" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --duration");
                    return ExitCode::FAILURE;
                };
                match val.parse::<u64>() {
                    Ok(d) if d >= 1 => cfg.duration_secs = Some(d),
                    _ => {
                        eprintln!("Invalid value for --duration: {val}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--tick-rate" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --tick-rate");
                    return ExitCode::FAILURE;
                };
                match val.parse::<u32>() {
                    Ok(hz) if hz >= 1 => cfg.tick_rate_hz = hz,
                    _ => {
                        eprintln!("Invalid value for --tick-rate: {val}");
                        return ExitCode::FAILURE;
                    }
                }
            }
            "--artifacts-dir" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("Missing value for --artifacts-dir");
                    return ExitCode::FAILURE;
                };
                cfg.artifacts_root = PathBuf::from(val);
                cfg.save_artifacts = true;
            }
            "--save-artifacts" => {
                cfg.save_artifacts = true;
            }
            other if other.starts_with('-') => {
                eprintln!("Unknown option: {other}");
                print_usage();
                return ExitCode::FAILURE;
            }
            positional => {
                if cfg.positional_filter.is_some() {
                    eprintln!("Unexpected extra positional argument: {positional}");
                    return ExitCode::FAILURE;
                }
                cfg.positional_filter = Some(positional.to_string());
            }
        }
        i += 1;
    }

    runner::run_suite(cfg)
}

#[cfg(not(feature = "net-reference"))]
fn run_reference_suite(_args: &[String]) -> ExitCode {
    eprintln!("Provider 'reference' is not compiled in. Rebuild with `--features net-reference`.");
    ExitCode::FAILURE
}

fn print_usage() {
    println!("sr2-p2p-harness — Dedicated headless WebRTC P2P E2E harness");
    println!();
    println!("Usage:");
    println!("  sr2-p2p-harness [suite] [filter] [options]");
    println!("      --provider <reference|lightyear>    Networking provider (default: reference)");
    println!("      --sync <state-sync|lockstep|rollback>");
    println!("      --input-delay <N> --prediction-window <N>");
    println!("      --mode <in-process|process>         Execution mode (lightyear: process only)");
    println!("      --suite <legacy|repro|state|net|stress|all>");
    println!("      --scenario <id-or-name>             Run matching scenario(s)");
    println!("      --peers <N>                         Filter scenarios by peer count");
    println!("      --profile <local|good|normal|poor|extreme>");
    println!("      --impairment <none|app|netem>");
    println!("      --seed <u64> --repeat <N> --duration <secs>");
    println!("      --save-artifacts --artifacts-dir <path>");
    println!("      --list                              List available scenarios");
    #[cfg(feature = "net-reference")]
    {
        println!();
        bot::print_bot_usage();
        println!();
        peer::print_peer_usage();
    }
    #[cfg(feature = "net-lightyear")]
    {
        println!();
        lightyear_suite::print_lightyear_peer_usage();
    }
}
