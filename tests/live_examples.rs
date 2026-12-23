//! Runs every example against a live FreeSWITCH: each must do what it documents and exit clean,
//! and a long-running one must report the call the test places.
//!
//! These tests require a live FreeSWITCH ESL; see docs/live-test-switch.md.
//! Run with: cargo test --test 'live_*' -- --ignored

mod live_common;

use freeswitch_esl_tokio::EslClient;
use live_common::{
    block_parse_under_test, channel_exists, connect, create_uuid, esl_env, kill_channel,
    lab_lo_port,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, OnceCell};

/// Longer than any example's own deadline.
const EXAMPLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Builds the examples and returns their paths, which only cargo's own report gives.
async fn example_binaries() -> &'static HashMap<String, PathBuf> {
    static BUILT: OnceCell<HashMap<String, PathBuf>> = OnceCell::const_new();
    BUILT
        .get_or_init(|| async {
            let mut cargo = Command::new(env!("CARGO"));
            cargo
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .args(["build", "--examples", "--features", "sdp"])
                .args(["--message-format", "json-render-diagnostics"])
                .stderr(Stdio::inherit());
            if !cfg!(debug_assertions) {
                cargo.arg("--release");
            }
            let built = cargo
                .output()
                .await
                .expect("cargo runs");
            assert!(
                built
                    .status
                    .success(),
                "the examples do not build"
            );
            String::from_utf8(built.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .filter(|message| message["target"]["kind"][0] == "example")
                .filter_map(|message| {
                    Some((
                        message["target"]["name"]
                            .as_str()?
                            .to_owned(),
                        message["executable"]
                            .as_str()?
                            .into(),
                    ))
                })
                .collect()
        })
        .await
}

/// A running example, its stdout and stderr merged by line.
struct Example {
    name: &'static str,
    child: Child,
    lines: mpsc::UnboundedReceiver<String>,
    seen: String,
}

impl Example {
    async fn start(name: &'static str, args: &[&str], envs: &[(&str, &str)]) -> Self {
        let env = esl_env();
        let mut child = Command::new(&example_binaries().await[name])
            .args(args)
            .env("ESL_HOST", &env.host)
            .env(
                "ESL_PORT",
                env.port
                    .to_string(),
            )
            .env("ESL_PASSWORD", &env.password)
            .env("ESL_BLOCK_PARSE", block_parse_under_test().to_string())
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1")
            .envs(
                envs.iter()
                    .copied(),
            )
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        let (tx, lines) = mpsc::unbounded_channel();
        forward(
            child
                .stdout
                .take()
                .unwrap(),
            tx.clone(),
        );
        forward(
            child
                .stderr
                .take()
                .unwrap(),
            tx,
        );
        Self {
            name,
            child,
            lines,
            seen: String::new(),
        }
    }

    /// Reads until a line holds every one of `parts`.
    async fn expect(&mut self, parts: &[&str]) {
        let found = tokio::time::timeout(EXAMPLE_TIMEOUT, async {
            while let Some(line) = self
                .lines
                .recv()
                .await
            {
                self.seen
                    .push_str(&line);
                self.seen
                    .push('\n');
                if parts
                    .iter()
                    .all(|part| line.contains(part))
                {
                    return true;
                }
            }
            false
        })
        .await;
        assert_eq!(
            found,
            Ok(true),
            "{}: no line with {parts:?} in:\n{}",
            self.name,
            self.seen
        );
    }

    /// Waits for the example to end by itself; whether it succeeded, and its output.
    async fn outcome(mut self) -> (bool, String) {
        let status = tokio::time::timeout(EXAMPLE_TIMEOUT, async {
            while let Some(line) = self
                .lines
                .recv()
                .await
            {
                self.seen
                    .push_str(&line);
                self.seen
                    .push('\n');
            }
            self.child
                .wait()
                .await
        })
        .await
        .unwrap_or_else(|_| panic!("{} did not end:\n{}", self.name, self.seen))
        .unwrap();
        (status.success(), self.seen)
    }

    /// [`outcome`](Self::outcome) of an example that must succeed.
    async fn finish(self) -> String {
        let name = self.name;
        let (success, output) = self
            .outcome()
            .await;
        assert!(success, "{name} failed:\n{output}");
        output
    }
}

fn forward(pipe: impl AsyncRead + Unpin + Send + 'static, tx: mpsc::UnboundedSender<String>) {
    tokio::spawn(async move {
        let mut lines = BufReader::new(pipe).lines();
        while let Some(line) = lines
            .next_line()
            .await
            .unwrap()
        {
            if tx
                .send(line)
                .is_err()
            {
                break;
            }
        }
    });
}

/// Places a call the test names, so an example's output can be tied to it.
async fn originate(client: &EslClient, uuid: &str, dial: &str, target: &str) {
    client
        .api(&format!(
            "originate {{origination_uuid={uuid}}}{dial} {target}"
        ))
        .await
        .expect("originate transport error")
        .api_result()
        .expect("originate failed");
}

#[tokio::test]
#[ignore = "needs a live FreeSWITCH ESL; see docs/live-test-switch.md"]
async fn live_example_one_shot_runs() {
    let (_client, _events, _permit) = connect().await;
    let runs: [(_, &[(&str, &str)], _); 8] = [
        ("inbound_client", &[], "--- "),
        ("bgapi_bench", &[("BENCH_COUNT", "50")], "failed=0"),
        ("originate_loopback_yaml", &[], "CUST-42"),
        (
            "originate_loopback_bowout",
            &[],
            "null/nearend = null/farend",
        ),
        ("outbound_test", &[], "done"),
        (
            "outbound_ivr_supervised",
            &[],
            "no digit collected; hung up",
        ),
        (
            "outbound_ivr_supervised",
            &[("IVR_ABANDON", "1")],
            "transferred to 9199",
        ),
        ("reexec_demo", &[], "re-exec demo complete"),
    ];
    for (name, envs, wanted) in runs {
        let mut attempts = 0;
        let (success, output) = loop {
            attempts += 1;
            let (success, output) = Example::start(name, &[], envs)
                .await
                .outcome()
                .await;
            // mod_loopback may run the socket before its far leg is bridged, which the IVR refuses.
            let unbridged = output.contains("ran on the loopback leg");
            if success || !unbridged || attempts == 3 {
                break (success, output);
            }
        };
        assert!(success, "{name} failed:\n{output}");
        assert!(
            output.contains(wanted),
            "{name}: no {wanted:?} in:\n{output}"
        );
    }
}

/// The call it places ends with it: a parked leg left behind stays up for good.
#[tokio::test]
#[ignore = "needs a live FreeSWITCH ESL; see docs/live-test-switch.md"]
async fn live_example_originate_hangs_up_its_call() {
    let (client, _events, _permit) = connect().await;
    let output = Example::start("originate_examples", &[], &[])
        .await
        .finish()
        .await;
    let (_, rest) = output
        .split_once("call created: ")
        .unwrap_or_else(|| panic!("no call in:\n{output}"));
    let uuid = &rest[..36];
    let left_up = channel_exists(&client, uuid).await;
    if left_up {
        kill_channel(&client, uuid).await;
    }
    assert!(!left_up, "{uuid} was still up after:\n{output}");
}

#[tokio::test]
#[ignore = "needs a live FreeSWITCH ESL; see docs/live-test-switch.md"]
async fn live_example_monitors_report_a_call() {
    let (client, _events, _permit) = connect().await;
    let uuid = create_uuid(&client).await;
    let short = &uuid[..8];
    let filter = ["-e", "ALL", "-f", "Unique-ID", "-v", &uuid];
    let until = ["-U", "Channel-State=CS_DESTROY", "-T", "50"];

    let mut tracker = Example::start("channel_tracker", &[], &[]).await;
    let mut codecs = Example::start("codec_monitor", &[], &[]).await;
    let mut listener = Example::start("event_listener", &[], &[]).await;
    let mut reconnecting = Example::start("reconnecting_client", &[], &[]).await;
    let mut sdp = Example::start("sdp_codec_string", &[], &[]).await;
    let mut filtered =
        Example::start("event_filter", &[&filter[..], &until[..]].concat(), &[]).await;
    tracker
        .expect(&["Listening for events"])
        .await;
    codecs
        .expect(&["Subscribed to events"])
        .await;
    listener
        .expect(&["listening for events"])
        .await;
    reconnecting
        .expect(&["Subscribed to events"])
        .await;
    sdp.expect(&["Subscribed to CHANNEL_ANSWER"])
        .await;
    filtered
        .expect(&["Ctrl+C to exit early"])
        .await;

    // An INVITE to the switch itself: sdp_codec_string needs an answer that carried SDP.
    let port = lab_lo_port(&client).await;
    let dial = format!("[origination_caller_id_number={short}]sofia/lab-lo/9199@127.0.0.1:{port}");
    originate(&client, &uuid, &dial, "&park()").await;

    tracker
        .expect(&["CHANNEL_ANSWER", short])
        .await;
    codecs
        .expect(&[short, "codec set"])
        .await;
    listener
        .expect(&["new call", short])
        .await;
    reconnecting
        .expect(&[short, "answered"])
        .await;
    sdp.expect(&[short, "absolute_codec_string"])
        .await;
    kill_channel(&client, &uuid).await;
    reconnecting
        .expect(&[short, "hangup"])
        .await;
    let output = filtered
        .finish()
        .await;
    assert!(output.contains(&uuid), "{output}");
}

#[tokio::test]
#[ignore = "needs a live FreeSWITCH ESL; see docs/live-test-switch.md"]
async fn live_example_outbound_server_answers_a_call() {
    let (client, _events, _permit) = connect().await;
    let port = std::net::TcpListener::bind("[::1]:0")
        .and_then(|free| free.local_addr())
        .unwrap()
        .port();
    let bind = format!("[::1]:{port}");
    let mut server = Example::start("outbound_server", &[], &[("ESL_BIND", &bind)]).await;
    server
        .expect(&["listening on"])
        .await;

    let uuid = create_uuid(&client).await;
    let target = format!("'&socket(::1:{port} async full)'");
    originate(&client, &uuid, "loopback/9199/test", &target).await;
    server
        .expect(&["session established"])
        .await;
    // The server only reads digits once it has subscribed and answered.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let sent = client
        .api(&format!("uuid_recv_dtmf {uuid} 9#"))
        .await;
    server
        .expect(&["hanging up at caller request"])
        .await;
    kill_channel(&client, &uuid).await;
    sent.unwrap()
        .api_result()
        .unwrap();
}
