//! Extract replay input from a fixed-roster Lockstep trace and run it without sockets.
//! Keep the original u64 IDs out of JS number conversions.
#[cfg(feature = "net-lightyear")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use sr2_networking::{ArenaJournalSpec, LockstepTickRecord, replay_arena_journal};
    use std::fs::File;
    use std::io::{BufRead, BufReader};
    use std::path::PathBuf;

    let mut args = std::env::args_os().skip(1);
    let source = File::open(args.next().ok_or("missing peer ticks JSONL")?)?;
    let end_tick = args
        .next()
        .ok_or("missing expected tick count")?
        .to_string_lossy()
        .parse()?;
    let out = PathBuf::from(args.next().ok_or("missing output folder")?);
    let mut rows = BufReader::new(source)
        .lines()
        .map(|line| {
            Ok::<LockstepTickRecord, Box<dyn std::error::Error>>(serde_json::from_str(&line?)?)
        })
        .peekable();
    let first = rows
        .peek()
        .ok_or("empty journal")?
        .as_ref()
        .map_err(|e| e.to_string())?;
    let epoch = first.epoch;
    let mut spec = ArenaJournalSpec {
        room_seed: first.snapshot.room_seed,
        tick_rate_hz: first.snapshot.tick_rate_hz,
        arena_half_extent: first.snapshot.arena_half_extent,
        roster: first.inputs_by_player.keys().copied().collect(),
        extra_units: first
            .snapshot
            .players
            .len()
            .checked_sub(first.inputs_by_player.len())
            .ok_or("fewer units than owners")?,
        end_tick,
        inputs_by_tick: Default::default(),
    };
    spec.validate()?;
    for (index, next) in rows.enumerate() {
        let row = next?;
        let tick = index as u64 + 1;
        if row.epoch != epoch
            || tick != row.gameplay_tick
            || tick != row.snapshot.tick
            || row.confirmed_tick != Some(tick)
            || row.is_replay
            || row.is_provisional
            || row.snapshot.room_seed != spec.room_seed
            || row.snapshot.tick_rate_hz != spec.tick_rate_hz
            || row.snapshot.arena_half_extent != spec.arena_half_extent
            || row.inputs_by_player.keys().ne(spec.roster.iter())
            || row.snapshot.players.len() != spec.roster.len() + spec.extra_units
        {
            return Err(
                format!("not a continuous, fixed-roster Lockstep journal at tick {tick}").into(),
            );
        }
        spec.inputs_by_tick.insert(tick, row.inputs_by_player);
    }
    if spec.inputs_by_tick.len() as u64 != end_tick {
        return Err(format!(
            "expected {end_tick} ticks, got {}",
            spec.inputs_by_tick.len()
        )
        .into());
    }
    serde_json::to_writer(File::create(out.join("journal.json"))?, &spec)?;
    let result = replay_arena_journal(std::env::consts::OS, &spec);
    serde_json::to_writer(File::create(out.join("native.json"))?, &result)?;
    Ok(())
}

#[cfg(not(feature = "net-lightyear"))]
fn main() -> std::process::ExitCode {
    eprintln!("The journal example requires --features net-lightyear");
    std::process::ExitCode::FAILURE
}
