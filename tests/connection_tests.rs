//! Integration tests using mock ESL server: connect/authenticate, event
//! delivery, concurrent commands, client clone, header decoding, event queue
//! sizing, connect-refused, and connection mode.

mod mock_server;

use freeswitch_esl_tokio::{
    AuthMethod, ConnectionMode, EslClient, EslConnectOptions, EslError, EslEvent, EslEventStream,
    EslEventType, EventHeader, EventOverflow, HeaderLookup, DEFAULT_ESL_PASSWORD,
};
use mock_server::{
    recv_event, setup_connected_pair, setup_connected_pair_with_options, setup_raw_pair,
    MockConnection,
};
use std::collections::{HashMap, VecDeque};
use std::time::Duration;
use tokio::net::TcpSocket;

#[tokio::test]
async fn test_connect_and_authenticate() {
    let (_, client, _events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;
    assert!(client.is_connected());
}

#[tokio::test]
async fn test_recv_event_plain() {
    let (mut mock, client, mut events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;

    // Subscribe to events (mock just replies OK)
    let subscribe_task = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .subscribe_events(
                    freeswitch_esl_tokio::EventFormat::Plain,
                    &[EslEventType::All],
                )
                .await
                .unwrap();
        }
    });

    // Mock reads the subscribe command and replies
    let _cmd = mock
        .read_command()
        .await
        .unwrap();
    mock.reply_ok()
        .await
        .unwrap();
    subscribe_task
        .await
        .unwrap();

    // Send an event from mock
    let mut headers = HashMap::new();
    headers.insert("Unique-ID".to_string(), "test-uuid-abc".to_string());
    headers.insert("Caller-Caller-ID-Number".to_string(), "1001".to_string());
    mock.send_event_plain("CHANNEL_CREATE", &headers)
        .await
        .unwrap();

    let event = recv_event(&mut events).await;
    assert_eq!(event.event_type(), Some(EslEventType::ChannelCreate));
    assert_eq!(event.unique_id(), Some("test-uuid-abc"));
}

#[tokio::test]
async fn test_concurrent_command_and_events() {
    let (mut mock, client, mut events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;

    // Send an event from mock first (before any command)
    let mut headers = HashMap::new();
    headers.insert("Unique-ID".to_string(), "event-uuid".to_string());
    mock.send_event_plain("CHANNEL_CREATE", &headers)
        .await
        .unwrap();

    // Now send an api command
    let api_task = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .api("status")
                .await
                .unwrap()
        }
    });

    // Mock reads the api command and replies
    let cmd = mock
        .read_command()
        .await
        .unwrap();
    assert!(cmd.starts_with("api status"));
    mock.reply_api("UP 0 years")
        .await
        .unwrap();

    let response = api_task
        .await
        .unwrap();
    assert_eq!(response.body(), Some("UP 0 years"));

    // The event should still be available
    let event = recv_event(&mut events).await;
    assert_eq!(event.event_type(), Some(EslEventType::ChannelCreate));
}

#[tokio::test]
async fn test_concurrent_api_commands() {
    let (mut mock, client, _events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;

    // Launch two api() calls concurrently from different tasks
    let client1 = client.clone();
    let client2 = client.clone();
    let task1 = tokio::spawn(async move {
        client1
            .api("status")
            .await
    });
    let task2 = tokio::spawn(async move {
        client2
            .api("version")
            .await
    });

    // The writer mutex serializes them: read cmd1, reply, read cmd2, reply
    let cmd1 = mock
        .read_command()
        .await
        .unwrap();
    assert!(cmd1.starts_with("api "), "first command: {}", cmd1);
    mock.reply_api("response-1")
        .await
        .unwrap();

    let cmd2 = mock
        .read_command()
        .await
        .unwrap();
    assert!(cmd2.starts_with("api "), "second command: {}", cmd2);
    mock.reply_api("response-2")
        .await
        .unwrap();

    let result1 = task1
        .await
        .unwrap()
        .unwrap();
    let result2 = task2
        .await
        .unwrap()
        .unwrap();

    // Both should succeed with their respective responses
    let bodies: Vec<&str> = vec![
        result1
            .body()
            .unwrap(),
        result2
            .body()
            .unwrap(),
    ];
    assert!(bodies.contains(&"response-1"));
    assert!(bodies.contains(&"response-2"));
}

#[tokio::test]
async fn test_client_clone() {
    let (mut mock, client, _events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;

    let client2 = client.clone();

    // Send command from clone
    let task = tokio::spawn(async move {
        client2
            .api("status")
            .await
    });

    let cmd = mock
        .read_command()
        .await
        .unwrap();
    assert!(cmd.starts_with("api status"));
    mock.reply_api("OK")
        .await
        .unwrap();

    let result = task
        .await
        .unwrap()
        .expect("the clone's command should succeed");
    assert_eq!(result.body(), Some("OK"));

    // Original client should also work
    let task2 = tokio::spawn(async move {
        client
            .api("version")
            .await
    });

    let cmd2 = mock
        .read_command()
        .await
        .unwrap();
    assert!(cmd2.starts_with("api version"));
    mock.reply_api("1.0")
        .await
        .unwrap();

    let result2 = task2
        .await
        .unwrap()
        .expect("the original client's command should succeed");
    assert_eq!(result2.body(), Some("1.0"));
}

#[tokio::test]
async fn test_heartbeat_event_headers() {
    let (mut mock, _client, mut events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;

    mock.send_heartbeat()
        .await
        .unwrap();

    let event = recv_event(&mut events).await;

    assert_eq!(event.event_type(), Some(EslEventType::Heartbeat));
    // Values should be percent-decoded
    assert_eq!(event.header_str("Event-Info"), Some("System Ready"));
    assert_eq!(
        event.header_str("Up-Time"),
        Some("0 years, 0 days, 1 hour, 23 minutes")
    );
    assert_eq!(event.header_str("Session-Count"), Some("5"));
    assert_eq!(event.header_str("Heartbeat-Interval"), Some("20"));
}

#[tokio::test]
async fn test_url_decoded_headers() {
    let (mut mock, _client, mut events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;

    let mut headers = HashMap::new();
    headers.insert("Caller-Caller-ID-Name".to_string(), "John Doe".to_string());
    headers.insert(
        "variable_sip_from_display".to_string(),
        "Test User (123)".to_string(),
    );
    mock.send_event_plain("CHANNEL_CREATE", &headers)
        .await
        .unwrap();

    let event = recv_event(&mut events).await;

    // Percent-encoded values should be decoded
    assert_eq!(
        event.header(EventHeader::CallerCallerIdName),
        Some("John Doe")
    );
    assert_eq!(
        event.header_str("variable_sip_from_display"),
        Some("Test User (123)")
    );
}

/// Events a `QueueFull` item stands for, `None` for any other item.
fn reported_drops(item: &Result<EslEvent, EslError>) -> Option<u64> {
    match item {
        Err(EslError::QueueFull { dropped, .. }) => Some(*dropped),
        _ => None,
    }
}

/// Sends one event, then a command round trip: once it returns, the reader has
/// put the event in the queue or dropped it.
async fn send_event_and_wait(mock: &mut MockConnection, client: &EslClient, uuid: &str) {
    mock.send_event_plain("CHANNEL_CREATE", [("Unique-ID", uuid)])
        .await
        .unwrap();
    barrier(mock, client).await;
}

/// A command round trip: the reader has dispatched everything sent before it.
async fn barrier(mock: &mut MockConnection, client: &EslClient) {
    let (reply, ()) = tokio::join!(client.noop(), async {
        mock.read_command()
            .await
            .unwrap();
        mock.reply_ok()
            .await
            .unwrap();
    });
    reply
        .expect("the barrier command is answered")
        .check()
        .expect("with +OK");
}

/// The next item, or a panic naming what was expected of it.
async fn next_item(events: &mut EslEventStream, expected: &str) -> Result<EslEvent, EslError> {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap_or_else(|_| panic!("nothing arrived, expected {expected}"))
        .unwrap_or_else(|| panic!("the stream ended, expected {expected}"))
}

/// Receives up to the event `uuid`, which must be the next event, and returns
/// the drops reported before it.
async fn drops_before_event(events: &mut EslEventStream, uuid: &str) -> u64 {
    let mut reported = 0;
    loop {
        let item = next_item(events, uuid).await;
        if let Some(dropped) = reported_drops(&item) {
            reported += dropped;
            continue;
        }
        let event = item.expect("only QueueFull may come between events");
        assert_eq!(event.header_str("Unique-ID"), Some(uuid));
        return reported;
    }
}

/// Overflows a queue of `size` by one event, then pops one event and sends one,
/// forty times over: none of those events may be missing. A pop here receives
/// until an event comes, passing over any `QueueFull`.
async fn overflow_then_pop_an_event_per_event_sent(size: usize) {
    let options = EslConnectOptions::new().with_event_queue_size(size);
    let (mut mock, client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;

    let mut expected: VecDeque<String> = (0..size)
        .map(|i| format!("queued-{i}"))
        .collect();
    for uuid in &expected {
        send_event_and_wait(&mut mock, &client, uuid).await;
    }
    send_event_and_wait(&mut mock, &client, "dropped").await;
    assert_eq!(client.dropped_event_count(), 1);

    let mut reported = 0;
    for i in 0..40 {
        let uuid = expected
            .pop_front()
            .expect("the queue is never empty here");
        reported += drops_before_event(&mut events, &uuid).await;
        let sent = format!("later-{i}");
        send_event_and_wait(&mut mock, &client, &sent).await;
        expected.push_back(sent);
    }
    for uuid in expected {
        reported += drops_before_event(&mut events, &uuid).await;
    }
    assert_eq!(client.dropped_event_count(), 1);
    assert_eq!(reported, 1);
}

#[tokio::test]
async fn popping_an_event_per_event_sent_loses_none_on_a_queue_of_eight() {
    overflow_then_pop_an_event_per_event_sent(8).await;
}

#[tokio::test]
async fn popping_an_event_per_event_sent_loses_none_on_a_queue_of_one() {
    overflow_then_pop_an_event_per_event_sent(1).await;
}

/// Overflows a queue of `size` by one event, then calls `recv()` exactly once
/// per event sent, forty times over. A `QueueFull` frees no slot, so the next
/// event is dropped too, and two reports in a row would starve the consumer.
async fn overflow_then_recv_once_per_event_sent(size: usize) {
    let options = EslConnectOptions::new().with_event_queue_size(size);
    let (mut mock, client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;

    let mut sent = 0u64;
    for _ in 0..=size {
        send_event_and_wait(&mut mock, &client, &sent.to_string()).await;
        sent += 1;
    }
    assert_eq!(client.dropped_event_count(), 1);

    let mut received: Vec<u64> = Vec::new();
    let mut reported = 0;
    let mut last_was_a_report = false;
    for step in 0..40 {
        let item = next_item(&mut events, "an event or a report").await;
        match reported_drops(&item) {
            Some(dropped) => {
                assert!(!last_was_a_report, "step {step}: two reports in a row");
                reported += dropped;
                last_was_a_report = true;
            }
            None => {
                received.push(sequence_number(item));
                last_was_a_report = false;
            }
        }
        send_event_and_wait(&mut mock, &client, &sent.to_string()).await;
        sent += 1;
    }
    mock.drop_connection()
        .await;
    while let Some(item) = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("the stream ends")
    {
        match reported_drops(&item) {
            Some(dropped) => reported += dropped,
            None => received.push(sequence_number(item)),
        }
    }
    assert!(
        received.is_sorted_by(|a, b| a < b),
        "out of order: {received:?}"
    );
    assert_eq!(received.len() as u64 + client.dropped_event_count(), sent);
    assert_eq!(reported, client.dropped_event_count());
}

fn sequence_number(item: Result<EslEvent, EslError>) -> u64 {
    item.expect("only QueueFull may come between events")
        .header_str("Unique-ID")
        .expect("the event carries its number")
        .parse()
        .expect("the number parses")
}

#[tokio::test]
async fn one_recv_per_event_sent_is_not_starved_on_a_queue_of_eight() {
    overflow_then_recv_once_per_event_sent(8).await;
}

#[tokio::test]
async fn one_recv_per_event_sent_is_not_starved_on_a_queue_of_one() {
    overflow_then_recv_once_per_event_sent(1).await;
}

/// No event has to follow the burst for the loss to be reported.
#[tokio::test]
async fn a_burst_that_ends_with_the_queue_full_is_reported() {
    let options = EslConnectOptions::new().with_event_queue_size(2);
    let (mut mock, client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;
    send_numbered_events(&mut mock, 5).await;
    barrier(&mut mock, &client).await;
    assert_eq!(client.dropped_event_count(), 3);

    let first = next_item(&mut events, "QueueFull").await;
    assert_eq!(reported_drops(&first), Some(3), "{first:?}");
    for uuid in ["uuid-0", "uuid-1"] {
        assert_eq!(drops_before_event(&mut events, uuid).await, 0);
    }
}

/// Three bursts of different sizes, the last one reported after the switch
/// closed: every loss is reported once.
#[tokio::test]
async fn reported_drops_add_up_to_the_count() {
    let options = EslConnectOptions::new().with_event_queue_size(3);
    let (mut mock, client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;
    let mut reported = 0;
    for burst in [4, 9] {
        send_numbered_events(&mut mock, burst).await;
        barrier(&mut mock, &client).await;
        for uuid in ["uuid-0", "uuid-1", "uuid-2"] {
            reported += drops_before_event(&mut events, uuid).await;
        }
    }
    send_numbered_events(&mut mock, 5).await;
    barrier(&mut mock, &client).await;
    mock.drop_connection()
        .await;
    let mut received = 0;
    while let Some(item) = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("the stream ends")
    {
        match reported_drops(&item) {
            Some(dropped) => reported += dropped,
            None => received += 1,
        }
    }
    assert_eq!(received, 3);
    assert_eq!(client.dropped_event_count(), 1 + 6 + 2);
    assert_eq!(reported, client.dropped_event_count());
}

/// A caller polling `recv()` inside a `select!` cancels it at every turn. Each
/// event is received once and in order or reported dropped, and each stray
/// reply is received once and in order.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recv_cancelled_at_every_turn_loses_nothing() {
    const SENT: u64 = 200;
    let options = EslConnectOptions::new().with_event_queue_size(4);
    let (mut mock, client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;
    let switch = tokio::spawn(async move {
        for i in 0..SENT {
            mock.send_event_plain("CHANNEL_CREATE", [("Unique-ID", i.to_string())])
                .await
                .unwrap();
            mock.reply_api(&i.to_string())
                .await
                .unwrap();
        }
        mock.drop_connection()
            .await;
    });

    let mut cancelled = 0u64;
    let mut reported = 0;
    let mut received: Vec<u64> = Vec::new();
    let mut replies: Vec<u64> = Vec::new();
    let drained = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let item = tokio::select! {
                biased;
                item = events.recv() => item,
                () = tokio::task::yield_now() => {
                    cancelled += 1;
                    continue;
                }
            };
            match item {
                None => break,
                Some(Err(EslError::UnsolicitedReply { response, .. })) => replies.push(
                    response
                        .body()
                        .expect("the reply has a body")
                        .parse()
                        .expect("the number parses"),
                ),
                Some(item) => match reported_drops(&item) {
                    Some(dropped) => reported += dropped,
                    None => received.push(sequence_number(item)),
                },
            }
        }
    });
    drained
        .await
        .expect("the stream ends");
    switch
        .await
        .unwrap();

    assert!(cancelled > 0, "no recv() was cancelled");
    assert_eq!(replies, (0..SENT).collect::<Vec<_>>());
    assert!(
        received.is_sorted_by(|a, b| a < b),
        "out of order: {received:?}"
    );
    assert_eq!(received.len() as u64 + reported, SENT);
    assert_eq!(reported, client.dropped_event_count());
}

/// What the lane still holds at the end comes before `None`, which stays.
#[tokio::test]
async fn the_end_of_the_stream_follows_every_report_and_stays() {
    let options = EslConnectOptions::new().with_event_queue_size(1);
    let (mut mock, client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;
    send_numbered_events(&mut mock, 2).await;
    barrier(&mut mock, &client).await;
    let first = next_item(&mut events, "QueueFull").await;
    assert_eq!(reported_drops(&first), Some(1), "{first:?}");
    // Dropped behind a report already returned, with an event still queued.
    send_numbered_events(&mut mock, 2).await;
    mock.drop_connection()
        .await;
    while client.is_connected() {
        tokio::task::yield_now().await;
    }

    assert_eq!(drops_before_event(&mut events, "uuid-0").await, 0);
    let last = next_item(&mut events, "QueueFull").await;
    assert_eq!(reported_drops(&last), Some(2), "{last:?}");
    for _ in 0..3 {
        let end = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("an ended stream does not wait");
        assert!(end.is_none(), "{end:?}");
    }
}

/// The stream outlives the last client without holding the socket open.
#[tokio::test]
async fn an_event_stream_alone_does_not_keep_the_socket_open() {
    let (mut mock, client, _events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;
    drop(client);
    let read = tokio::time::timeout(Duration::from_secs(5), mock.read_command())
        .await
        .expect("the switch sees the client close");
    assert_eq!(
        read.unwrap_err()
            .kind(),
        std::io::ErrorKind::UnexpectedEof
    );
}

#[tokio::test]
async fn test_event_queue_size_zero_clamped() {
    let options = EslConnectOptions::new().with_event_queue_size(0);
    let (mut mock, _client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;

    // Should still work: size 0 is clamped to 1
    let mut headers = HashMap::new();
    headers.insert("Unique-ID".to_string(), "test-uuid".to_string());
    mock.send_event_plain("CHANNEL_CREATE", &headers)
        .await
        .unwrap();

    let event = recv_event(&mut events).await;
    assert_eq!(event.event_type(), Some(EslEventType::ChannelCreate));
}

// --- TCP connection refused ---

#[tokio::test]
async fn connect_refused_returns_connection_error() {
    // Bound and never listening: the kernel refuses every dial to the port, and
    // no other test's ephemeral bind can take it while this socket holds it.
    let socket = TcpSocket::new_v6().expect("create an IPv6 socket");
    socket
        .bind(
            "[::]:0"
                .parse()
                .expect("a socket address"),
        )
        .expect("bind an ephemeral port");
    let port = socket
        .local_addr()
        .expect("a bound socket has a local address")
        .port();

    let err = EslClient::connect("localhost", port, "pw")
        .await
        .unwrap_err();
    assert!(
        err.is_connection_error(),
        "connection refused should be a connection error, got: {err}"
    );
}

#[tokio::test]
async fn test_connection_mode_inbound() {
    let (_, client, _events) = setup_connected_pair(DEFAULT_ESL_PASSWORD).await;
    assert_eq!(client.connection_mode(), ConnectionMode::Inbound);
}

#[tokio::test]
async fn test_connection_mode_outbound() {
    use tokio::net::TcpStream;

    let (listener, port) = setup_raw_pair().await;

    let (accept_result, _mock_stream) = tokio::join!(
        EslClient::accept_outbound(&listener),
        TcpStream::connect(("localhost", port))
    );

    let (client, _events) = accept_result.unwrap();
    assert_eq!(client.connection_mode(), ConnectionMode::Outbound);
    assert_eq!(client.auth_truncation(), None);
}

/// The `userauth` reply for a user with these permissions, cut as
/// mod_event_socket's `reply[512]` cuts it, NUL included.
fn userauth_reply(allowed_events: &str) -> String {
    let mut reply = format!(
        "~Reply-Text: +OK accepted\nAllowed-Events: {allowed_events}\n\
         Allowed-API: show uuid_dump\nAllowed-LOG: false\n\n"
    );
    reply.truncate(511);
    format!("Content-Type: command/reply\n{}", &reply[1..])
}

/// A cut `userauth` reply authenticates and is handed over whole, and the next
/// command gets its own reply; an uncut one reports nothing.
#[tokio::test]
async fn a_cut_userauth_reply_is_reported_on_the_client() {
    for (allowed_events, want) in [
        ("HEARTBEAT".to_string(), None),
        (
            "sofia::gateway_state ".repeat(21),
            Some("Allowed-API may be cut short, Allowed-LOG is missing"),
        ),
    ] {
        let reply = userauth_reply(&allowed_events);
        let (listener, port) = setup_raw_pair().await;
        let options = EslConnectOptions::new().with_connect_timeout(Duration::from_millis(500));
        let method = AuthMethod::user("many-events@default", DEFAULT_ESL_PASSWORD).unwrap();
        let (connected, mut mock) = tokio::join!(
            EslClient::connect_with_auth("localhost", port, method, options),
            async {
                let (stream, _) = listener
                    .accept()
                    .await
                    .unwrap();
                let mut mock = MockConnection::from_stream(stream);
                mock.send_raw("Content-Type: auth/request\n\n")
                    .await
                    .unwrap();
                mock.read_command()
                    .await
                    .unwrap();
                mock.send_raw(&reply)
                    .await
                    .unwrap();
                mock
            }
        );
        let (client, _events) = connected.unwrap();

        let truncation = client.auth_truncation();
        assert_eq!(truncation.map(|t| t.reply()), want.map(|_| reply.as_str()));
        if let (Some(truncation), Some(want)) = (truncation, want) {
            let shown = truncation.to_string();
            assert!(shown.ends_with(want), "{shown}");
            assert!(!shown.contains("gateway_state"), "{shown}");
        }

        let (answer, ()) = tokio::join!(client.api("version"), async {
            mock.read_command()
                .await
                .unwrap();
            mock.reply_api("1.0")
                .await
                .unwrap();
        });
        assert_eq!(
            answer
                .unwrap()
                .body(),
            Some("1.0")
        );
    }
}

/// Send `count` CHANNEL_CREATE events carrying a sequential `Unique-ID`.
async fn send_numbered_events(mock: &mut MockConnection, count: usize) {
    for i in 0..count {
        let mut headers = HashMap::new();
        headers.insert("Unique-ID".to_string(), format!("uuid-{}", i));
        mock.send_event_plain("CHANNEL_CREATE", &headers)
            .await
            .unwrap();
    }
}

/// Poll `probe` until it holds or the deadline passes.
async fn wait_until<F: Fn() -> bool>(probe: F, within: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    while tokio::time::Instant::now() < deadline {
        if probe() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    probe()
}

#[tokio::test]
async fn block_mode_stalls_instead_of_dropping() {
    let options = EslConnectOptions::new()
        .with_event_queue_size(1)
        .with_event_overflow(EventOverflow::BlockFor(Duration::from_secs(30)));
    let (mut mock, client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;

    send_numbered_events(&mut mock, 3).await;

    // The second event cannot fit and parks the reader on queue capacity.
    assert!(
        wait_until(|| client.event_stall_count() > 0, Duration::from_secs(5)).await,
        "reader never stalled"
    );
    assert_eq!(client.dropped_event_count(), 0, "block mode must not drop");

    for i in 0..3 {
        let event = recv_event(&mut events).await;
        assert_eq!(
            event.header_str("Unique-ID"),
            Some(format!("uuid-{}", i).as_str()),
            "events must arrive in wire order"
        );
    }
    assert!(client.event_stall_duration() > Duration::ZERO);
}

#[tokio::test]
async fn block_mode_falls_back_to_drop_past_budget() {
    let options = EslConnectOptions::new()
        .with_event_queue_size(1)
        .with_event_overflow(EventOverflow::BlockFor(Duration::from_millis(100)));
    let (mut mock, client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;

    send_numbered_events(&mut mock, 4).await;

    assert!(
        wait_until(|| client.dropped_event_count() > 0, Duration::from_secs(5)).await,
        "budget expiry must fall back to dropping"
    );

    barrier(&mut mock, &client).await;

    let first = next_item(&mut events, "QueueFull").await;
    assert_eq!(
        reported_drops(&first),
        Some(client.dropped_event_count()),
        "{first:?}"
    );
}

/// One wait per stall: a consumer that stays stuck costs the reader one budget,
/// not one per event, so the reply behind the events comes through. Once an
/// event has fitted again the next stall has a budget of its own.
#[tokio::test]
async fn a_stuck_consumer_costs_one_budget_per_stall() {
    let options = EslConnectOptions::new()
        .with_event_queue_size(1)
        .with_event_overflow(EventOverflow::BlockFor(Duration::from_millis(100)));
    let (mut mock, client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;
    let mut reported = 0;
    for stall in 1..=2 {
        send_numbered_events(&mut mock, 10).await;
        barrier(&mut mock, &client).await;
        assert_eq!(client.event_stall_count(), stall);
        assert_eq!(client.dropped_event_count(), 9 * stall);
        reported += drops_before_event(&mut events, "uuid-0").await;
        assert_eq!(reported, client.dropped_event_count());
    }
}

#[tokio::test]
async fn block_mode_stall_does_not_trip_liveness() {
    let options = EslConnectOptions::new()
        .with_event_queue_size(1)
        .with_event_overflow(EventOverflow::BlockFor(Duration::from_secs(30)));
    let (mut mock, client, mut events) =
        setup_connected_pair_with_options(DEFAULT_ESL_PASSWORD, options).await;
    client.set_liveness_timeout(Duration::from_secs(3));

    send_numbered_events(&mut mock, 2).await;
    assert!(
        wait_until(|| client.event_stall_count() > 0, Duration::from_secs(5)).await,
        "reader never stalled"
    );

    // Outlast the liveness threshold while parked, then release the reader.
    tokio::time::sleep(Duration::from_secs(5)).await;
    let _ = recv_event(&mut events).await;
    let _ = recv_event(&mut events).await;

    // Long enough for an idle tick to evaluate liveness after the stall.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(
        client.is_connected(),
        "stall time must not count against liveness: {:?}",
        client.status()
    );

    send_numbered_events(&mut mock, 1).await;
    let _ = recv_event(&mut events).await;
}
