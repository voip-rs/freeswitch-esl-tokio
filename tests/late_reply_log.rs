//! The reader's log lines against the credential rule. Alone in its binary,
//! since it installs the process-wide tracing subscriber.

mod mock_server;

use freeswitch_esl_tokio::{EslError, DEFAULT_ESL_PASSWORD};
use mock_server::setup_connected_pair;
use std::sync::OnceLock;
use std::time::Duration;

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

/// The one subscriber of this binary, installed by whichever test runs first.
fn captured_log() -> CapturedLog {
    static LOG: OnceLock<CapturedLog> = OnceLock::new();
    LOG.get_or_init(|| {
        let log = CapturedLog::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("the only subscriber in this binary");
        log
    })
    .clone()
}

impl CapturedLog {
    fn text(&self) -> String {
        String::from_utf8(
            self.0
                .lock()
                .unwrap()
                .clone(),
        )
        .unwrap()
    }
}

/// A late reply's text is subscriber data (a `getvar` value): the warning that
/// it went to the event stream names its length, never the text.
#[tokio::test]
async fn late_reply_warning_does_not_quote_the_reply_text() {
    let log = captured_log();

    let (mut mock, client, _events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;
    client.set_command_timeout(Duration::from_millis(100));
    let late = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .api("status")
                .await
        }
    });
    mock.read_command()
        .await
        .unwrap();
    assert!(matches!(
        late.await
            .unwrap(),
        Err(EslError::CommandTimeout { .. })
    ));

    client.set_command_timeout(Duration::from_secs(5));
    let next = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .api("version")
                .await
        }
    });
    mock.read_command()
        .await
        .unwrap();
    mock.reply_raw_text("late-getvar-sentinel")
        .await
        .unwrap();
    mock.reply_api("1.0")
        .await
        .unwrap();
    let reply = next
        .await
        .unwrap()
        .expect("the reply after the late one reaches its command");
    assert_eq!(reply.body(), Some("1.0"));

    let text = log.text();
    assert!(
        text.contains("late command/reply"),
        "no late-reply warning: {text}"
    );
    assert!(!text.contains("late-getvar-sentinel"), "{text}");
}

/// A command dropped with its reply already in hand, once the event stream has
/// returned `None`: the log is the one place left to name the reply, and it
/// gives the ticket, never the text.
#[tokio::test]
async fn a_reply_recovered_after_the_end_is_logged_without_its_text() {
    let log = captured_log();
    let (mut mock, client, mut events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;
    let mut command = Box::pin(client.api("status"));
    tokio::select! {
        biased;
        early = &mut command => panic!("no reply was sent: {early:?}"),
        written = mock.read_command() => { written.unwrap(); }
    }
    mock.reply_api("guard-body-sentinel")
        .await
        .unwrap();
    mock.drop_connection()
        .await;
    let end = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("the reader exits on EOF");
    assert!(end.is_none(), "{end:?}");

    drop(command);
    let text = log.text();
    let reported: Vec<_> = text
        .lines()
        .filter(|line| line.contains("late api/response for command #"))
        .collect();
    assert_eq!(reported.len(), 1, "{text}");
    assert!(reported[0].contains("not delivered"), "{text}");
    assert!(!text.contains("guard-body-sentinel"), "{text}");
}
