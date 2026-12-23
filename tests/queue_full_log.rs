//! The reader's queue-full warning, counted rather than repeated. Alone in its
//! binary, since it installs the process-wide tracing subscriber.

mod mock_server;

use std::time::Duration;

use freeswitch_esl_tokio::{
    EslClient, EslConnectOptions, EslError, EslEventStream, DEFAULT_ESL_PASSWORD,
};
use mock_server::{setup_connected_pair_with_options, MockConnection};

/// Collects formatted log lines for one test.
#[derive(Clone, Default)]
struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap()
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl CapturedLog {
    fn warnings(&self) -> usize {
        String::from_utf8(
            self.0
                .lock()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .lines()
        .filter(|line| line.contains("queue full"))
        .count()
    }
}

/// Sends `sent` events and waits until `dropped` more have been counted.
async fn overflow(mock: &mut MockConnection, client: &EslClient, sent: usize, dropped: u64) {
    let expected = client.dropped_event_count() + dropped;
    for i in 0..sent {
        mock.send_event_plain("CHANNEL_CREATE", [("Unique-ID", i.to_string())])
            .await
            .unwrap();
    }
    // Answered once the reader has dispatched every one of them.
    let (reply, ()) = tokio::join!(client.noop(), async {
        mock.read_command()
            .await
            .unwrap();
        mock.reply_ok()
            .await
            .unwrap();
    });
    reply
        .unwrap()
        .check()
        .unwrap();
    assert_eq!(client.dropped_event_count(), expected);
}

/// Receives until `count` events came, passing over the `QueueFull` reports.
async fn pop_events(events: &mut EslEventStream, count: usize) {
    let mut popped = 0;
    while popped < count {
        let item = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("an item is queued")
            .expect("the stream stays open");
        match item {
            Ok(_) => popped += 1,
            Err(EslError::QueueFull { .. }) => {}
            Err(e) => panic!("unexpected error: {e}"),
        }
    }
}

/// An overloaded consumer drops many events in a row: one warning for the
/// run, the total on `dropped_event_count()`, not one line per event. The next
/// one waits for the queue to drain to half its size, or to empty for one.
#[tokio::test]
async fn an_overflow_warns_once_until_the_queue_has_drained() {
    let log = CapturedLog::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    tracing::subscriber::set_global_default(subscriber)
        .expect("the only subscriber in this binary");

    let options = EslConnectOptions::new().with_event_queue_size(1);
    let (mut mock, client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;
    overflow(&mut mock, &client, 20, 19).await;
    assert_eq!(log.warnings(), 1);
    pop_events(&mut events, 1).await;
    overflow(&mut mock, &client, 3, 2).await;
    assert_eq!(log.warnings(), 2, "drained empty");

    let options = EslConnectOptions::new().with_event_queue_size(4);
    let (mut mock, client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;
    overflow(&mut mock, &client, 6, 2).await;
    assert_eq!(log.warnings(), 3);
    pop_events(&mut events, 1).await;
    overflow(&mut mock, &client, 3, 2).await;
    assert_eq!(log.warnings(), 3, "still over half full");
    pop_events(&mut events, 2).await;
    overflow(&mut mock, &client, 4, 2).await;
    assert_eq!(log.warnings(), 4, "drained to half");
}
