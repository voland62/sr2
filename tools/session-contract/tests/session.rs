mod fake;

use std::time::Duration;

use fake::{FakeSession, LOCAL, frame};
use sr2_protocol::session::{GameSession, SessionError, SessionState};
use sr2_session_contract::{Case, ORDER};

const STEP: Duration = Duration::from_millis(50);

fn case<'a>(
    session: &'a mut dyn GameSession,
    steps: &'a mut dyn Iterator<Item = Duration>,
) -> Case<'a> {
    Case {
        session,
        room: "contract",
        steps,
    }
}

#[test]
fn session_01_lifecycle() {
    let mut fake = FakeSession::new(frame(0, None));
    case(&mut fake, &mut std::iter::repeat_n(STEP, 8)).lifecycle();
    assert_eq!(fake.accepted, [ORDER]);
}

#[test]
fn session_02_move_order() {
    let mut fake = FakeSession::new(frame(0, Some(0)));
    fake.at(STEP, frame(1, Some(0)));
    fake.at(STEP * 2, frame(2, Some(1)));
    fake.at(STEP * 3, frame(3, Some(2)));
    case(&mut fake, &mut std::iter::repeat_n(STEP, 8)).move_order();
    assert_eq!(fake.accepted, [ORDER]);
}

#[test]
fn session_03_confirmation() {
    let mut fake = FakeSession::new(frame(0, None));
    fake.at(STEP, frame(1, Some(1)));
    fake.at(STEP * 2, frame(2, Some(1)));
    fake.at(STEP * 3, frame(3, Some(2)));
    case(&mut fake, &mut std::iter::repeat_n(STEP, 8)).confirmation();
}

// Only the fixture knows the concrete type. The consumer sees a borrowed session.
fn consume(session: &mut dyn GameSession) -> Result<(), SessionError> {
    session.join("contract")?;
    assert_eq!(session.state(), SessionState::Connecting);
    assert_eq!(session.submit(ORDER), Err(SessionError::NotReady));
    session.poll()?;
    session.submit(ORDER)?;
    session.advance(STEP / 2)?;
    assert_eq!(session.snapshot().unwrap().tick, 40);
    session.advance(STEP / 2)?;
    let snapshot = session.snapshot().unwrap();
    assert_eq!(snapshot.tick, 41);
    assert_eq!(snapshot.players[0].id, LOCAL);
    assert_eq!(snapshot.players[0].position, [13.25, 0.6, -7.75]);
    session.poll()
}

#[test]
fn session_04_substitution() {
    let mut fake = FakeSession::new(frame(40, None));
    let mut sentinel = frame(41, None);
    sentinel.0.players[0].position = [13.25, 0.6, -7.75];
    fake.at(STEP, sentinel);
    fake.fail_at(STEP, "fixture connection lost");
    assert_eq!(
        consume(&mut fake),
        Err(SessionError::Connection("fixture connection lost".into()))
    );
    assert_eq!(fake.state(), SessionState::Failed);
    assert_eq!(fake.accepted, [ORDER]);
    assert_eq!(fake.submit(ORDER), Err(SessionError::NotReady));
    fake.leave();
    assert_eq!(fake.state(), SessionState::Idle);
}

// Negative controls feed invalid observations through the same public consumer.
// A timeout or failure in setup cannot satisfy these expected assertion messages.
fn invalid_confirmation(confirmed: Option<u64>) {
    let mut fake = FakeSession::new(frame(5, Some(5)));
    fake.at(STEP, frame(6, confirmed));
    case(&mut fake, &mut std::iter::repeat_n(STEP, 4)).confirmation();
}

#[test]
#[should_panic(expected = "confirmation ahead of simulation")]
fn session_03_rejects_future_confirmation() {
    invalid_confirmation(Some(7));
}

#[test]
#[should_panic(expected = "confirmation regressed")]
fn session_03_rejects_regression() {
    invalid_confirmation(Some(4));
}

#[test]
#[should_panic(expected = "confirmation regressed")]
fn session_03_rejects_lost_confirmation() {
    invalid_confirmation(None);
}

#[test]
fn session_03_unknown_is_not_tick_zero() {
    let mut fake = FakeSession::new(frame(0, None));
    fake.at(STEP, frame(1, Some(0)));
    fake.join("contract").unwrap();
    fake.poll().unwrap();
    assert_eq!(fake.progress().unwrap().confirmed, None);
    fake.advance(STEP).unwrap();
    assert_eq!(fake.progress().unwrap().confirmed, Some(0));
}
