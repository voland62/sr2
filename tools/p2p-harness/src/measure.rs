//! The benchmark coordinator owns only process lifetime, start/finish barriers and
//! observation. Every peer independently runs the regular P2P session and its own clock.
use crate::network_profile::NetworkProfile;
use serde::Deserialize;
use serde_json::{Value, json};
use sr2_protocol::MoveInput;
use std::{
    error::Error,
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
    time::{Duration, Instant},
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    provider: String,
    url: String,
    room: String,
    sync: String,
    hz: u32,
    fps: u32,
    peers: usize,
    #[cfg_attr(not(feature = "net-lightyear"), allow(dead_code))]
    delay: u16,
    #[cfg_attr(not(feature = "net-lightyear"), allow(dead_code))]
    window: u16,
    history: usize,
    units: usize,
    seed: u64,
    end_tick: u64,
    profile: NetworkProfile,
    impairment: String,
    timeout_ms: u64,
    actions: Vec<Vec<Action>>,
}

#[derive(Deserialize)]
struct Action {
    at_ms: u64,
    tick: u64,
    input: Option<MoveInput>,
    order: Option<(u64, [f32; 2])>,
}

fn line(out: &mut BufWriter<File>, value: &impl serde::Serialize) -> Result<()> {
    serde_json::to_writer(&mut *out, value)?;
    writeln!(out)?;
    Ok(())
}

/// Serializes an `ArenaSnapshot` while adding exact decimal `id_str` fields on every player
/// so JS verifiers never lose precision on 64-bit `PlayerId` values above `2^53`.
fn snapshot_with_exact_ids(snap: &sr2_protocol::ArenaSnapshot) -> Value {
    let players: Vec<Value> = snap
        .players
        .iter()
        .map(|p| {
            json!({
                "id": p.id,
                "id_str": p.id.to_string(),
                "color_index": p.color_index,
                "position": p.position,
                "velocity": p.velocity,
                "yaw": p.yaw,
                "input": p.input,
                "move_target": p.move_target,
            })
        })
        .collect();
    json!({
        "tick": snap.tick,
        "tick_rate_hz": snap.tick_rate_hz,
        "room_seed": snap.room_seed,
        "room_seed_str": snap.room_seed.to_string(),
        "arena_half_extent": snap.arena_half_extent,
        "players": players,
    })
}

pub fn run(args: &[String]) -> Result<()> {
    let [directory, slot] = args else {
        return Err("expected output directory and slot".into());
    };
    let dir = Path::new(directory);
    let i: usize = slot.parse()?;
    let cfg: Config = serde_json::from_slice(&fs::read(dir.join("config.json"))?)?;
    if cfg.units < cfg.peers || cfg.units > 256 || cfg.fps == 0 || cfg.hz == 0 || i >= cfg.peers {
        return Err("invalid dimensions".into());
    }
    if cfg.provider == "reference" || cfg.sync == "state-sync" {
        #[cfg(feature = "net-reference")]
        {
            return run_reference_peer(dir, i, &cfg);
        }
        #[cfg(not(feature = "net-reference"))]
        {
            return Err(
                "reference provider is not compiled in (enable feature net-reference)".into(),
            );
        }
    }
    #[cfg(feature = "net-lightyear")]
    {
        run_lightyear_peer(dir, i, &cfg)
    }
    #[cfg(not(feature = "net-lightyear"))]
    {
        Err("lightyear provider is not compiled in (enable feature net-lightyear)".into())
    }
}

#[cfg(feature = "net-lightyear")]
fn run_lightyear_peer(dir: &Path, i: usize, cfg: &Config) -> Result<()> {
    use sr2_networking::{
        LightyearAvianSession, LightyearSessionConfig, TransportFaultConfig, TransportFaultRule,
    };
    use sr2_protocol::session::{Command, GameEvent, GameSession, SessionState, SyncMode};

    fn err(e: sr2_protocol::session::SessionError) -> String {
        format!("{e:?}")
    }

    let my_id = 1001 + i as u64;
    let actions = cfg.actions.get(i).ok_or("no script for this slot")?;
    let spec = cfg.profile.spec();
    let injector = match cfg.impairment.as_str() {
        "app" => Some(TransportFaultConfig {
            rules: vec![TransportFaultRule::NetworkProfile {
                seed: cfg.seed.wrapping_add(my_id),
                one_way_delay_ms: spec.one_way_delay_ms,
                jitter_ms: spec.jitter_ms,
                loss_percent_x100: (spec.loss_percent * 100.0).round() as u32,
            }],
        }),
        "none" | "netem" => None,
        _ => return Err("bad impairment mode".into()),
    };
    let mode = match cfg.sync.as_str() {
        "lockstep" => SyncMode::Lockstep,
        "rollback" => SyncMode::Rollback,
        _ => return Err("unknown sync".into()),
    };
    let mut s = LightyearAvianSession::new(LightyearSessionConfig {
        sync_mode: mode,
        signaling_url: cfg.url.clone(),
        tick_rate_hz: cfg.hz,
        room_seed_override: Some(cfg.seed),
        player_id_override: Some(my_id),
        input_delay_ticks: cfg.delay,
        prediction_window_ticks: cfg.window,
        lockstep_history_window: cfg.history,
        state_history_ticks: cfg.history as u16,
        enable_perf_metrics: true,
        extra_units: cfg.units - cfg.peers,
        expected_peers: cfg.peers,
        test_fault_injector: injector,
        handshake_timeout: Duration::from_secs(24),
        ..Default::default()
    });
    let file = |suffix: &str| dir.join(format!("peer-{i}-{suffix}"));
    let mut ticks = BufWriter::new(File::create(file("ticks.jsonl"))?);
    let mut traffic = BufWriter::new(File::create(file("delivery.jsonl"))?);
    let mut frames = BufWriter::new(File::create(file("frames.jsonl"))?);
    let mut timeline = BufWriter::new(File::create(file("timeline.jsonl"))?);
    let mut events: Vec<Value> = vec![];
    let init = Instant::now();
    s.join(&cfg.room).map_err(err)?;
    while s.state() != SessionState::Ready {
        s.poll().map_err(err)?;
        if init.elapsed().as_secs() > 26 {
            return Err("handshake timeout".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let diag = s.diagnostics();
    let before = diag.traffic;
    let current = s.config();
    let init_snap = s.snapshot();
    let arena_half_extent = init_snap.as_ref().map_or(24.0_f32, |v| v.arena_half_extent);
    let roster_str: Vec<String> = diag.roster.iter().map(u64::to_string).collect();
    let neighbors_str: Vec<String> = diag.connected_peers.iter().map(u64::to_string).collect();
    let initial = json!({"slot":i,"pid":std::process::id(),"id":diag.local_player_id,
        "id_str":diag.local_player_id.map(|v| v.to_string()),
        "roster":diag.roster,"roster_str":roster_str,"seed":current.room_seed_override,"peers":current.expected_peers,
        "sync":match current.sync_mode {SyncMode::Rollback=>"rollback",SyncMode::Lockstep=>"lockstep",_=>"invalid"},
        "handshake_ms":init.elapsed().as_millis(),"hz":current.tick_rate_hz,"fps":cfg.fps,
        "window":current.prediction_window_ticks,"delay":current.input_delay_ticks,
        "history":s.memory_footprint().history_window_ticks,"units":init_snap.as_ref().map(|v|v.players.len()),
        "started":diag.p2p_started,"start":diag.p2p_start_tick,"substeps":diag.substep_count,
        "physics":{
            "engine":"avian_3d",
            "arena_half_extent":arena_half_extent,
            "cube_half_extent":0.6_f32,
            "move_speed":9.5_f32,
            "accel":42.0_f32,
            "turn_speed":2.6_f32,
            "auto_align_speed":10.0_f32,
            "move_target_arrival_radius":0.35_f32,
            "substeps":diag.substep_count,
            "dt":1.0_f32 / (current.tick_rate_hz as f32),
        },
        "hash":diag.initial_state_hash,"poses":init_snap.map(snapshot_with_exact_ids),
        "neighbors":diag.connected_peers,"neighbors_str":neighbors_str});
    fs::write(file("ready.json"), serde_json::to_vec(&initial)?)?;
    while !dir.join("start").exists() {
        s.poll().map_err(err)?;
        if init.elapsed().as_secs() > 30 {
            return Err("start barrier timeout".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let start = Instant::now();
    let tick = Duration::from_secs_f64(1.0 / f64::from(cfg.hz));
    let mut next_action = 0;
    let mut frame = 0_u64;
    let mut last_confirmed = 0;
    let mut peak = s.memory_footprint();
    let mut pauses = Vec::new();
    let mut last_mem = 0;
    let mut completed = false;
    let mut failure = None;
    let mut effect_end_us = None;
    loop {
        let time_us = start.elapsed().as_micros() as u64;
        if time_us > cfg.timeout_ms * 1000 {
            failure = Some("timeout".to_owned());
            break;
        }
        // No lockstep pause or prediction-window stall may defer input collection.
        while let Some(a) = actions
            .get(next_action)
            .filter(|a| a.at_ms * 1000 <= time_us)
        {
            let cmd = match (a.input, a.order) {
                (Some(v), None) => Command::Input(v),
                (None, Some((id, target))) => Command::MoveOrder { id, target },
                _ => {
                    failure = Some("bad benchmark action".to_owned());
                    break;
                }
            };
            if let Err(e) = s.submit_benchmark_action(a.tick, cmd) {
                failure = Some(err(e));
                break;
            }
            line(
                &mut timeline,
                &json!({"submit_us":time_us,"action":next_action,"tick":a.tick}),
            )?;
            next_action += 1;
        }
        if failure.is_some() {
            break;
        }
        let frame_now = time_us * cfg.fps as u64 / 1_000_000;
        if frame_now <= frame {
            std::thread::sleep(Duration::from_micros(900));
            continue;
        }
        let frame_at = start.elapsed();
        let skipped = frame_now - frame - 1;
        frame = frame_now;
        if let Err(e) = s.poll() {
            failure = Some(err(e));
            break;
        }
        let due = (time_us * u64::from(cfg.hz) / 1_000_000).min(cfg.end_tick);
        let mut made = 0;
        // Feed each due fixed interval once. An outstanding paused interval
        // already lives in the session accumulator, including on the last tick.
        while s.progress().ok_or("lost session")?.calculated < due && made < 8 {
            let dt = if s.is_lockstep_paused() {
                Duration::ZERO
            } else {
                tick
            };
            if let Err(e) = s.advance(dt) {
                failure = Some(err(e));
                break;
            }
            if s.is_lockstep_paused() {
                break;
            }
            made += 1;
        }
        if failure.is_some() {
            break;
        }
        let p = s.progress().ok_or("missing progress")?;
        let conf = p.confirmed.unwrap_or(0);
        if conf < last_confirmed || conf > p.calculated || p.calculated > cfg.end_tick {
            return Err("invalid progression".into());
        }
        last_confirmed = conf;
        if p.calculated == cfg.end_tick && effect_end_us.is_none() {
            effect_end_us = Some(start.elapsed().as_micros());
        }
        let now_us = start.elapsed().as_micros();
        for GameEvent::OrderApplied {
            tick,
            player,
            id,
            epoch,
        } in s.drain_events()
        {
            events
                .push(json!({"tick":tick,"player":player,"id":id,"epoch":epoch,"seen_us":now_us}));
        }
        let corrections = s.drain_rollback_corrections();
        let replay_us: u64 = corrections.iter().map(|r| r.duration_us).sum();
        line(
            &mut frames,
            &json!({"frame":frame,"wall_us":now_us,"skipped":skipped,
            "calculated":p.calculated,"confirmed":conf,"replay_us":replay_us,
            "work_us":(start.elapsed()-frame_at).as_micros(),"corrections":corrections}),
        )?;
        if p.calculated >= last_mem + 5 || conf == cfg.end_tick {
            let mem = s.memory_footprint();
            if mem.total_history_bytes > peak.total_history_bytes {
                peak = mem;
            }
            last_mem = p.calculated;
        }
        for rec in s.drain_lockstep_tick_records() {
            line(&mut ticks, &rec)?;
        }
        for rec in s.drain_delivery_log() {
            line(&mut traffic, &rec)?;
        }
        pauses.extend(s.drain_lockstep_pauses());
        if conf == cfg.end_tick {
            completed = true;
            break;
        }
    }
    let duration_us = start.elapsed().as_micros();
    let d = s.diagnostics();
    let a = d.traffic;
    let perf = s.perf_metrics();
    let drop_count = d.lockstep_tick_records_dropped
        + d.rollback_corrections_dropped
        + d.lockstep_pauses_dropped
        + s.delivery_log_dropped()
        + perf.step_samples_dropped
        + perf.command_latencies_dropped
        + perf.rollback_samples_dropped;
    let report = json!({"initial":initial,"elapsed_us":duration_us,"calculated_end_us":effect_end_us,
        "confirmed":last_confirmed,"complete":completed,"failure":failure,"submitted":next_action,
        "perf":perf,"peak_history":peak,"commands":events,"pauses":pauses,"records_dropped":drop_count,
        "tx_bytes":a.ch0_tx_bytes+a.ch1_tx_bytes-before.ch0_tx_bytes-before.ch1_tx_bytes,
        "rx_bytes":a.ch0_rx_bytes+a.ch1_rx_bytes-before.ch0_rx_bytes-before.ch1_rx_bytes,
        "handshake_rx_bytes":before.ch0_rx_bytes+before.ch1_rx_bytes,"handshake_tx_bytes":before.ch0_tx_bytes+before.ch1_tx_bytes,
        "impairment":s.app_impairment_stats(),"ledger":s.ledger_stats()});
    for w in [&mut ticks, &mut frames, &mut timeline, &mut traffic] {
        w.flush()?;
    }
    fs::write(file("report.tmp"), serde_json::to_vec(&report)?)?;
    fs::rename(file("report.tmp"), file("report.json"))?;
    if !completed {
        return Err("incomplete measurement".into());
    }
    // Continue serving retransmits after our own END while slower peers catch up.
    let wait = Instant::now();
    while !dir.join("finish").exists() && wait.elapsed().as_secs() < 30 {
        s.poll().map_err(err)?;
        std::thread::sleep(Duration::from_millis(3));
    }
    Ok(())
}

/// Real `ArenaNetSession` (`net-reference` / `state-sync`) measurement peer for apples-to-apples
/// response latency, CPU cost, traffic, and own Phase 1.5 pairwise error reporting.
/// Never synthesizes fake confirmation ticks or compares hashes against Avian.
#[cfg(feature = "net-reference")]
fn run_reference_peer(dir: &Path, i: usize, cfg: &Config) -> Result<()> {
    use sr2_networking::ArenaNetSession;

    let actions = cfg.actions.get(i).ok_or("no script for this slot")?;
    if cfg.units != cfg.peers {
        return Err("reference state-sync supports units == peers only".into());
    }
    let mut session = ArenaNetSession::new_solo(cfg.hz, &cfg.room, &cfg.url);
    if cfg.impairment == "app" && cfg.profile != NetworkProfile::Local {
        let spec = cfg.profile.spec();
        session.set_test_network_profile(
            cfg.seed.wrapping_add(1001 + i as u64),
            spec.one_way_delay_ms,
            spec.jitter_ms,
            (spec.loss_percent * 100.0).round() as u32,
        );
    }

    let file = |suffix: &str| dir.join(format!("peer-{i}-{suffix}"));
    let mut ticks = BufWriter::new(File::create(file("ticks.jsonl"))?);
    let mut frames = BufWriter::new(File::create(file("frames.jsonl"))?);
    let mut timeline = BufWriter::new(File::create(file("timeline.jsonl"))?);

    let init = Instant::now();
    session.join_room(&cfg.room, &cfg.url);
    let fixed_dt = 1.0_f32 / (cfg.hz as f32);

    while session.peer_count() + 1 < cfg.peers
        || session.sim().players().len() < cfg.peers
        || session.local_player_id().is_none()
    {
        session.poll_network();
        if init.elapsed().as_secs() > 24 {
            return Err("reference mesh handshake timeout".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    let local_id = session.local_player_id().ok_or("missing local_player_id")?;
    // Exchange only immutable slot identities here. All gameplay still uses WebRTC.
    fs::write(file("role.tmp"), local_id.to_string())?;
    fs::rename(file("role.tmp"), file("role"))?;
    let paths: Vec<_> = (0..cfg.peers)
        .map(|p| dir.join(format!("peer-{p}-role")))
        .collect();
    while !paths.iter().all(|p| p.exists()) {
        session.poll_network();
        if init.elapsed().as_secs() > 26 {
            return Err("reference role exchange timeout".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let roles = paths
        .iter()
        .map(|p| -> Result<u64> { Ok(fs::read_to_string(p)?.parse()?) })
        .collect::<Result<Vec<_>>>()?;
    // Drain startup announcements before applying the shared tick-zero fixture.
    let settle = Instant::now();
    while settle.elapsed() < Duration::from_millis(200) {
        session.poll_network();
        std::thread::sleep(Duration::from_millis(2));
    }
    if !session.test_start_layout(cfg.seed, &roles) {
        return Err("reference transport roster differs from scenario roles".into());
    }
    let mut roster: Vec<u64> = session.sim().players().keys().copied().collect();
    roster.sort_unstable();
    let neighbors: Vec<u64> = roster
        .iter()
        .copied()
        .filter(|&id| id != local_id)
        .collect();
    let roster_str: Vec<String> = roster.iter().map(u64::to_string).collect();
    let neighbors_str: Vec<String> = neighbors.iter().map(u64::to_string).collect();
    let tx_before = session.traffic_stats().map_or(0u64, |t| t.tx_bytes);
    let rx_before = session.traffic_stats().map_or(0u64, |t| t.rx_bytes);
    let start_sim_tick = session.sim().tick;
    let init_snap = session.sim().to_snapshot();
    let initial = json!({
        "slot": i,
        "pid": std::process::id(),
        "id": local_id,
        "id_str": local_id.to_string(),
        "roster": roster,
        "roster_str": roster_str,
        "seed": cfg.seed,
        "peers": cfg.peers,
        "sync": "state-sync",
        "handshake_ms": init.elapsed().as_millis(),
        "hz": cfg.hz,
        "fps": cfg.fps,
        "window": 0,
        "delay": 0,
        "history": cfg.history,
        "units": session.sim().players().len(),
        "started": true,
        "start": start_sim_tick,
        "substeps": 1,
        "physics": {
            "engine": "sr2_simulation_reference",
            "arena_half_extent": session.sim().arena_half_extent,
            "cube_half_extent": sr2_simulation::arena::PLAYER_CUBE_HALF_EXTENT,
            "move_speed": sr2_simulation::arena::PLAYER_MOVE_SPEED,
            "accel": sr2_simulation::arena::PLAYER_ACCEL,
            "turn_speed": sr2_simulation::arena::PLAYER_TURN_SPEED,
            "auto_align_speed": sr2_simulation::arena::PLAYER_AUTO_ALIGN_SPEED,
            "move_target_arrival_radius": sr2_simulation::arena::MOVE_TARGET_ARRIVAL_RADIUS,
            "substeps": 1,
            "dt": session.sim().dt,
        },
        "hash": session.sim().state_hash_hex(),
        "poses": snapshot_with_exact_ids(&init_snap),
        "neighbors": neighbors,
        "neighbors_str": neighbors_str,
    });
    fs::write(file("ready.json"), serde_json::to_vec(&initial)?)?;

    while !dir.join("start").exists() {
        session.poll_network();
        if init.elapsed().as_secs() > 30 {
            return Err("reference start barrier timeout".into());
        }
        std::thread::sleep(Duration::from_millis(2));
    }

    let start = Instant::now();
    if session.sim().state_hash_hex() != initial["hash"] {
        return Err("reference fixture changed before start".into());
    }
    let mut next_action = 0usize;
    let mut frame = 0_u64;
    let mut step_samples: Vec<Value> = Vec::new();
    let mut cmd_latencies: Vec<Value> = Vec::new();
    let mut pending_cmds: Vec<(&'static str, Option<u64>, Instant)> = Vec::new();
    let mut last_snap_bytes = 0usize;
    let mut executed_rel_ticks = 0_u64;
    let mut completed = false;
    let mut failure: Option<String> = None;

    loop {
        let time_us = start.elapsed().as_micros() as u64;
        if time_us > cfg.timeout_ms * 1000 {
            failure = Some("timeout".to_owned());
            break;
        }
        while let Some(a) = actions
            .get(next_action)
            .filter(|a| a.at_ms * 1000 <= time_us)
        {
            let submit_at = Instant::now();
            match (a.input, a.order) {
                (Some(v), None) => {
                    session.set_local_input(v, fixed_dt);
                    pending_cmds.push(("direct_control", None, submit_at));
                }
                (None, Some((id, target))) => {
                    session.issue_local_move_order(target[0], target[1]);
                    pending_cmds.push(("rts_order", Some(id), submit_at));
                }
                _ => {
                    failure = Some("bad benchmark action".to_owned());
                    break;
                }
            }
            line(
                &mut timeline,
                &json!({"submit_us": time_us, "action": next_action, "tick": a.tick}),
            )?;
            next_action += 1;
        }
        if failure.is_some() {
            break;
        }

        let frame_now = time_us * cfg.fps as u64 / 1_000_000;
        if frame_now <= frame {
            std::thread::sleep(Duration::from_micros(900));
            continue;
        }
        let frame_at = start.elapsed();
        let skipped = frame_now - frame - 1;
        frame = frame_now;
        session.poll_network();

        let due = (time_us * u64::from(cfg.hz) / 1_000_000).min(cfg.end_tick);
        let mut made = 0;
        while executed_rel_ticks < due && made < 8 {
            let t0 = Instant::now();
            session.step_tick();
            let step_us = t0.elapsed().as_micros() as u64;
            let s0 = Instant::now();
            let snap = session.sim().to_snapshot();
            let hash = session.sim().state_hash_hex();
            last_snap_bytes = serde_json::to_vec(&snap).map_or(0, |v| v.len());
            let save_us = s0.elapsed().as_micros() as u64;
            let now_done = Instant::now();

            executed_rel_ticks += 1;
            made += 1;

            for (kind, order_id, submitted_at) in pending_cmds.drain(..) {
                let local_effect_us =
                    now_done.saturating_duration_since(submitted_at).as_micros() as u64;
                cmd_latencies.push(json!({
                    "kind": kind,
                    "apply_tick": executed_rel_ticks,
                    "order_id": order_id,
                    "local_effect_us": local_effect_us,
                    "confirmed_us": null,
                }));
            }
            step_samples.push(json!({
                "tick": executed_rel_ticks,
                "step_us": step_us,
                "snapshot_save_us": save_us,
                "total_us": step_us + save_us,
            }));
            line(
                &mut ticks,
                &json!({
                    "tick": executed_rel_ticks,
                    "sim_tick": snap.tick,
                    "state_hash": hash,
                    "snapshot": snapshot_with_exact_ids(&snap),
                }),
            )?;
        }

        let now_us = start.elapsed().as_micros();
        line(
            &mut frames,
            &json!({
                "frame": frame,
                "wall_us": now_us,
                "skipped": skipped,
                "calculated": executed_rel_ticks,
                "confirmed": null,
                "replay_us": 0,
                "work_us": (start.elapsed() - frame_at).as_micros(),
            }),
        )?;

        if executed_rel_ticks >= cfg.end_tick {
            completed = true;
            break;
        }
    }

    let duration_us = start.elapsed().as_micros();
    let tx_bytes = session
        .traffic_stats()
        .map_or(0u64, |t| t.tx_bytes)
        .saturating_sub(tx_before);
    let rx_bytes = session
        .traffic_stats()
        .map_or(0u64, |t| t.rx_bytes)
        .saturating_sub(rx_before);
    let diag = session.sync_diagnostics();
    let hash_history_bytes = sr2_networking::HASH_HISTORY_CAPACITY * 96;
    let peak = json!({
        "state_history_est_bytes": last_snap_bytes,
        "lightyear_component_history_est_bytes": 0,
        "input_ledger_bytes": 0,
        "hash_record_history_bytes": hash_history_bytes,
        "total_history_bytes": last_snap_bytes + hash_history_bytes,
        "snapshot_serialized_bytes": last_snap_bytes,
        "checkpoint_serialized_bytes": 0,
        "entity_count": session.sim().players().len(),
        "history_window_ticks": sr2_networking::HASH_HISTORY_CAPACITY,
    });
    let report = json!({
        "initial": initial,
        "elapsed_us": duration_us,
        "calculated_end_us": duration_us,
        "confirmed": null,
        "complete": completed,
        "failure": failure,
        "submitted": next_action,
        "perf": {
            "step_samples": step_samples,
            "rollback_samples": [],
            "command_latencies": cmd_latencies,
            "confirm_lag_ticks_samples": [],
            "memory_footprint": peak,
            "step_samples_dropped": 0,
            "rollback_samples_dropped": 0,
            "command_latencies_dropped": 0,
        },
        "peak_history": peak,
        "commands": [],
        "pauses": [],
        "records_dropped": 0,
        "tx_bytes": tx_bytes,
        "rx_bytes": rx_bytes,
        "impairment": session.test_impairment_stats().map(|st| json!({
            "packets_seen": st.packets_seen,
            "packets_dropped": st.packets_dropped,
            "packets_delayed": st.packets_delayed,
        })),
        "reference_metrics": {
            "sync_status": format!("{:?}", diag.status),
            "checks_sent": diag.checks_sent,
            "checks_matched": diag.checks_matched,
            "checks_equal": diag.checks_equal,
            "checks_mismatched": diag.checks_mismatched,
        },
    });
    for w in [&mut ticks, &mut frames, &mut timeline] {
        w.flush()?;
    }
    fs::write(file("report.tmp"), serde_json::to_vec(&report)?)?;
    fs::rename(file("report.tmp"), file("report.json"))?;
    if !completed {
        return Err("incomplete reference measurement".into());
    }

    let wait = Instant::now();
    while !dir.join("finish").exists() && wait.elapsed().as_secs() < 15 {
        session.poll_network();
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}
