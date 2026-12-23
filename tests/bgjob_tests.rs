//! Integration tests using mock ESL server: which jobs a `BgJobTracker` still
//! holds after each way its `bgapi` can fail to return a Job-UUID.

mod mock_server;

use freeswitch_esl_tokio::mock::{MockBackgroundJob, MockConnection};
use freeswitch_esl_tokio::{BgJobTracker, EslError, EslEventStream, DEFAULT_ESL_PASSWORD};
use mock_server::{recv_event, setup_connected_pair};
use std::time::Duration;

/// Sends `tracker.bgapi("status")` and closes the connection once the switch
/// has read it.
async fn lose_the_connection(tracker: &mut BgJobTracker<&str>) -> EslError {
    let (mut mock, client, _events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;
    let (lost, ()) = tokio::join!(tracker.bgapi(&client, "status", "ctx"), async {
        mock.read_command()
            .await
            .unwrap();
        mock.drop_connection()
            .await;
    });
    lost.expect_err("the connection ended before the reply")
}

/// The one job still tracked, completed by the `BACKGROUND_JOB` the switch
/// fires once it has run.
async fn complete_the_tracked_job(
    tracker: &mut BgJobTracker<&str>,
    mock: &mut MockConnection,
    events: &mut EslEventStream,
) {
    let job_uuid = {
        let (job_uuid, ctx) = tracker
            .iter()
            .next()
            .expect("the job is still tracked");
        assert_eq!(*ctx, "ctx");
        job_uuid.to_string()
    };
    assert_eq!(tracker.pending_count(), 1);

    mock.send_background_job(
        &MockBackgroundJob::new(job_uuid.as_str(), "status"),
        "+OK up\n",
    )
    .await
    .unwrap();
    let event = recv_event(events).await;
    let (ctx, result) = tracker
        .try_complete(&event)
        .expect("the event is the tracked job's");
    assert_eq!((ctx, result.body()), ("ctx", Some("+OK up\n")));
    assert_eq!(tracker.pending_count(), 0);
}

/// The switch may have run a command whose reply is only late.
#[tokio::test]
async fn a_timed_out_bgapi_stays_tracked_and_completes() {
    let (mut mock, client, mut events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;
    client.set_command_timeout(Duration::from_millis(50));
    let mut tracker = BgJobTracker::new();
    let (timed_out, _) = tokio::join!(tracker.bgapi(&client, "status", "ctx"), mock.read_command());
    assert!(
        matches!(timed_out, Err(EslError::CommandTimeout { .. })),
        "{timed_out:?}"
    );
    complete_the_tracked_job(&mut tracker, &mut mock, &mut events).await;
}

#[tokio::test]
async fn a_bgapi_dropped_before_its_reply_still_completes() {
    let (mut mock, client, mut events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;
    let mut tracker = BgJobTracker::new();
    tokio::select! {
        biased;
        early = tracker.bgapi(&client, "status", "ctx") => panic!("no reply was sent: {early:?}"),
        written = mock.read_command() => { written.unwrap(); }
    }
    complete_the_tracked_job(&mut tracker, &mut mock, &mut events).await;
}

/// `BACKGROUND_JOB` reaches every client, the one connected next included.
#[tokio::test]
async fn a_bgapi_cut_off_from_its_reply_completes_on_the_next_connection() {
    let mut tracker = BgJobTracker::new();
    let err = lose_the_connection(&mut tracker).await;
    assert!(err.is_connection_error(), "{err:?}");

    let (mut mock, _client, mut events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;
    complete_the_tracked_job(&mut tracker, &mut mock, &mut events).await;
}

/// A job that cannot have run is not left waiting for a result.
#[tokio::test]
async fn a_refused_bgapi_leaves_nothing_tracked() {
    let (mut mock, client, mut events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;
    let mut tracker = BgJobTracker::new();
    let assert_untracked = |tracker: &BgJobTracker<&str>, err: &EslError| {
        assert_eq!(tracker.pending_count(), 0, "{err:?}");
    };

    let (denied, ()) = tokio::join!(tracker.bgapi(&client, "status", "ctx"), async {
        mock.read_command()
            .await
            .unwrap();
        mock.reply_err("permission denied")
            .await
            .unwrap();
    });
    let err = denied.expect_err("the switch refused it");
    assert!(err.is_permission_denied(), "{err:?}");
    assert_untracked(&tracker, &err);

    let err = tracker
        .bgapi(&client, "status\n\napi version", "ctx")
        .await
        .expect_err("the library refused it");
    assert!(
        matches!(err, EslError::WireTerminatorInField { .. }),
        "{err:?}"
    );
    assert_untracked(&tracker, &err);

    mock.drop_connection()
        .await;
    assert!(events
        .recv()
        .await
        .is_none());
    let err = tracker
        .bgapi(&client, "status", "ctx")
        .await
        .expect_err("the connection has ended");
    assert!(matches!(err, EslError::NotConnected), "{err:?}");
    assert_untracked(&tracker, &err);
}
