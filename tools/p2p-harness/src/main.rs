#[allow(dead_code)]
mod assertions;
mod bot;
#[allow(dead_code)]
mod cluster;
#[allow(dead_code)]
mod network_profile;
#[allow(dead_code)]
mod observer;
mod peer;
mod runner;
#[allow(dead_code)]
mod scenarios;
#[allow(dead_code)]
mod state_diff;

use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::cluster::ExecutionMode;
use crate::network_profile::{ImpairmentMode, NetworkProfile};
use crate::runner::RunnerConfig;

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        return runner::run_suite(RunnerConfig::default());
    }

    match args[0].as_str() {
        "-h" | "--help" | "help" => {
            print_usage();
            ExitCode::SUCCESS
        }
        "bot" => bot::run_bot(&args[1..]),
        "peer" => peer::run_peer(&args[1..]),
        "suite" => parse_and_run_suite(&args[1..]),
        _ => parse_and_run_suite(&args),
    }
}

fn parse_and_run_suite(args: &[String]) -> ExitCode {
    let mut cfg = RunnerConfig::default();
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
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

fn print_usage() {
    println!("sr2-p2p-harness — Dedicated headless WebRTC P2P E2E harness (zero-Bevy)");
    println!();
    println!("Usage:");
    println!("  sr2-p2p-harness [suite] [filter] [options]");
    println!("      --mode <in-process|process>         Execution mode (default: in-process)");
    println!("      --suite <legacy|repro|state|net|stress|all>");
    println!("      --scenario <id-or-name>             Run matching scenario(s)");
    println!("      --peers <N>                         Filter scenarios by peer count");
    println!("      --profile <local|good|normal|poor|extreme>");
    println!("      --impairment <none|app|netem>");
    println!("      --seed <u64> --repeat <N> --duration <secs>");
    println!("      --save-artifacts --artifacts-dir <path>");
    println!("      --list                              List available scenarios");
    println!();
    bot::print_bot_usage();
    println!();
    peer::print_peer_usage();
}
