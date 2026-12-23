//! Put a document on an outbound INVITE without it crossing the dial string.
//!
//! A `sip_multipart` value set in the originate's `{...}` block goes through
//! the switch's value tokenizer, which eats apostrophes and reads backslashes.
//! `execute_on_originate` runs an application on the new channel before that
//! channel's session thread starts — before mod_sofia builds the INVITE — so a
//! Lua loader there can read the document from a file and set the variable
//! itself. The block then carries two paths and nothing else.
//!
//! Usage: FREESWITCH_VERSION=1.10.12 cargo run --example originate_multipart_file -- <endpoint> <script> <document>
//!   <endpoint>  a dial string such as sofia/internal/1000@pbx.example.com;
//!               never a loopback, which the hook wedges in CS_INIT
//!   <script>    examples/load_multipart.lua, at the path FreeSWITCH sees it
//!   <document>  the XML to carry, at the path FreeSWITCH sees it
//!   Configure via ESL_HOST, ESL_PORT, ESL_PASSWORD env vars; FREESWITCH_VERSION
//!   (or ESL_BLOCK_PARSE for a dev build) is the parser revision rendered for.
//!   Requires FreeSWITCH with `mod_lua`.
//!
//! The endpoint rings for up to 30 s, and the call is hung up before the
//! example ends.
//!
//! Both paths are opened by FreeSWITCH, in its mount namespace and under its
//! uid, so a path that exists here and not there fails on the switch and the
//! INVITE goes out without the part. The `lua` API check below runs the loader
//! through the switch first for exactly that reason.

#[path = "common/block_parse.rs"]
mod block_parse;
mod common;
#[path = "common/hang_up.rs"]
mod hang_up;

use freeswitch_esl_tokio::commands::{ExecuteOn, UuidGetVar};
use freeswitch_esl_tokio::variables::SofiaVariable;
use freeswitch_esl_tokio::{
    Application, ChannelVariable, DialStringCarrier, DialStringTarget, Endpoint, EslClient,
    EslResult, MultipartBody, Originate, Variables, VariablesType, UNDEF_VALUE,
};
use hang_up::hang_up;
use std::time::Duration;

/// How long the switch lets the far end ring.
const RING_TIMEOUT: Duration = Duration::from_secs(30);

/// Past the ring timeout, so the switch gives up before this example does.
const REPLY_TIMEOUT: Duration = Duration::from_secs(40);

/// A `-ERR` from `api` is data, not a transport failure, and this example
/// wants to say which command produced it.
async fn api_ok(client: &EslClient, cmd: &str) -> Result<String, Box<dyn std::error::Error>> {
    let resp = client
        .api(cmd)
        .await?;
    let out = resp
        .api_result()
        .map_err(|e| format!("{cmd}: {}", e.display_chain()))?;
    Ok(out.to_string())
}

/// The loader has two modes: run by the hook on a session it sets the
/// variable, run through the `lua` API with no session it reports whether it
/// could read the document. `luarun` would not do: it answers `+OK` before the
/// script runs, whatever happens.
async fn check_loader(client: &EslClient, script: &str, document: &str) -> EslResult<String> {
    let resp = client
        .api(&format!("lua {script} {document}"))
        .await?;
    Ok(resp
        .api_result()?
        .to_string())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args()
        .skip(1)
        .collect();
    let [endpoint, script, document] = args.as_slice() else {
        return Err("usage: originate_multipart_file <endpoint> <script> <document>".into());
    };
    // Escaping depends on the switch's parser revision, which the crate never
    // asks the switch for, so the version is stated in the environment.
    let block_parse = block_parse::block_parse_from_env()?;
    // Read as it would be written on an `api originate` line.
    let target = DialStringTarget::new(DialStringCarrier::EslApi, block_parse);
    let endpoint = Endpoint::parse_for(endpoint, target)?;

    let (client, _events) = common::connect_from_env().await?;

    if api_ok(&client, "module_exists mod_lua").await? != "true" {
        return Err("mod_lua is not loaded on the switch".into());
    }
    match check_loader(&client, script, document).await? {
        ok if ok.starts_with("ok ") => println!("loader check: {ok}"),
        other => return Err(format!("loader check failed on the switch: {other}").into()),
    }

    // Chosen here so the channel can be killed even if no reply ever names it.
    let uuid = api_ok(&client, "create_uuid").await?;

    // `ExecuteOn::lua` refuses a path with a space, which mod_lua would split.
    let hook = ExecuteOn::lua(script, [document.as_str()])?;
    let mut vars = Variables::new(VariablesType::Default);
    vars.insert(ChannelVariable::OriginationUuid.as_str(), uuid.clone())?;
    vars.insert(
        ChannelVariable::ExecuteOnOriginate.as_str(),
        hook.to_string(),
    )?;
    let endpoint = endpoint.with_variables(vars)?;
    let originate = Originate::application(endpoint, Application::simple("park"))?
        .with_timeout(RING_TIMEOUT)?;
    let line = originate.render(block_parse);
    println!("{line}");

    // Hang up whatever happened: a parked leg otherwise stays up for good.
    let shown = call_and_show_parts(&client, &line, &uuid).await;
    hang_up(&client, &uuid).await;
    client
        .disconnect()
        .await?;
    shown
}

/// Places the call and prints the parts mod_sofia was given for its INVITE.
async fn call_and_show_parts(
    client: &EslClient,
    originate: &str,
    uuid: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    // `api originate` blocks while the far end rings, far past the default
    // command timeout.
    client
        .api_with_timeout(originate, REPLY_TIMEOUT)
        .await?
        .api_result()?;
    println!("leg {uuid} is up");

    // What the hook set is what mod_sofia put in the INVITE: one `type:body`
    // entry per part, which `MultipartBody` reads back.
    let raw = api_ok(
        client,
        &UuidGetVar::new(uuid, SofiaVariable::SipMultipart.as_str())?.to_string(),
    )
    .await?;
    // `uuid_getvar` answers `_undef_` for a variable that is not set.
    if raw == UNDEF_VALUE {
        println!("sip_multipart is not set: the loader did not run, see the switch log");
    } else {
        for item in MultipartBody::parse(&raw)?.items() {
            println!(
                "part {}: {} bytes",
                item.mime_type,
                item.data
                    .len()
            );
        }
    }
    Ok(())
}
