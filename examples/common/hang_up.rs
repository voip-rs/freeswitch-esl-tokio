//! The cleanup an example that placed a call runs on every exit. Included by
//! path, like `env.rs`, by the examples that have a call to take down.

use freeswitch_esl_tokio::commands::UuidKill;
use freeswitch_esl_tokio::{EslClient, EslError};

/// `uuid_kill`, reporting the outcome instead of returning it: the caller is
/// already on its way out, often with an error of its own.
pub async fn hang_up(client: &EslClient, uuid: &str) {
    let reply = client
        .api(&UuidKill::new(uuid).to_string())
        .await
        .and_then(|resp| {
            resp.api_result()
                .map(str::to_string)
        });
    match reply {
        Ok(_) => println!("hung up {uuid}"),
        // Normal after a failed originate, or once the other leg took it down.
        Err(EslError::CommandFailed { reply_text, .. })
            if reply_text.contains("No such channel") =>
        {
            println!("{uuid} is already gone")
        }
        Err(e) => eprintln!("could not hang up {uuid}: {}", e.display_chain()),
    }
}
