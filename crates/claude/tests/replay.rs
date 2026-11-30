//! Every scenario, replayed from its recorded fixture. Re-record with the `record` binary.

use std::path::PathBuf;

use nc_claude::testkit::{self, Driver, fixture, replay};
use nc_claude::{Event, Session};

/// The crate's folder where the tests run, which need not be where they were built.
fn manifest_dir() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("run by cargo or nextest"))
}

async fn replay_scenario(name: &str) {
    let runs = testkit::SCENARIOS
        .iter()
        .find(|(n, _)| *n == name)
        .expect("known scenario")
        .1;
    let dir = manifest_dir().join("fixtures");
    for run in 0..runs {
        let path = dir.join(testkit::fixture_name(name, run, runs));
        let lines = fixture::load(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        let (t, fake) = replay::transport(lines);
        let (session, events, _init) = Session::start(t, None).await.expect("initialize");
        let mut d = Driver::new(session, events);
        let r = testkit::run(name, run, &mut d).await;
        let log = d.close().await;
        fake.await
            .unwrap()
            .unwrap_or_else(|e| panic!("{name} run {run}: fixture mismatch: {e}"));
        r.unwrap_or_else(|e| panic!("{name} run {run}: {e}"));
        assert!(
            matches!(log.last(), Some(Event::Exited { .. })),
            "Exited is the last event"
        );
    }
}

#[tokio::test]
async fn allow() {
    replay_scenario("allow").await;
}

#[tokio::test]
async fn deny() {
    replay_scenario("deny").await;
}

#[tokio::test]
async fn interrupt() {
    replay_scenario("interrupt").await;
}

#[tokio::test]
async fn interrupt_approval() {
    replay_scenario("interrupt-approval").await;
}

#[tokio::test]
async fn resume() {
    replay_scenario("resume").await;
}

#[test]
fn every_scenario_has_a_test() {
    let src = include_str!("replay.rs");
    for (name, _) in testkit::SCENARIOS {
        assert!(
            src.contains(&format!("replay_scenario(\"{name}\")")),
            "no test for {name}"
        );
    }
}

/// The fake must notice when the adapter does something other than what was recorded:
/// the deny scenario against the allow fixture answers "deny" where "allow" was recorded.
#[tokio::test]
async fn replay_detects_a_different_answer() {
    let path = manifest_dir().join("fixtures/allow.ndjson");
    let (t, fake) = replay::transport(fixture::load(&path).unwrap());
    let (session, events, _) = Session::start(t, None).await.unwrap();
    let mut d = Driver::new(session, events);
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        testkit::run("deny", 0, &mut d),
    )
    .await;
    drop(d);
    let err = fake.await.unwrap().expect_err("mismatch reported");
    assert!(err.contains("control_response:success:allow"), "{err}");
}
