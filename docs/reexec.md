# Re-Exec Support for Zero-Downtime Binary Upgrades

Re-exec keeps the authenticated, subscribed socket across an upgrade,
because a reconnect loses the events fired meanwhile.

1. The reader stops exactly at a message boundary. It finishes the
   message in progress and takes nothing further off the socket.
2. A full event queue refuses the re-exec. The connection is untouched;
   read the queue and try again.
3. The application processes every event in its `EslEventStream`, up to
   `None`, before it calls `exec()`. That is its job, not the library's.
4. Everything the switch sends after the boundary waits in the socket,
   which the next process inherits.

No byte is lost under these four rules, so nothing here compensates for
one. Do not add a second buffer, a list of events to carry over, a
replay, a new descriptor or a wait for queue space: each breaks a rule
above to solve a problem the rules do not have. A teardown that cannot
keep them is refused.

## Overview

Long-running ESL daemons can upgrade their binary without dropping
the FreeSWITCH connection. The process receives a signal (e.g. SIGUSR2),
serializes application state, extracts the TCP socket file descriptor
from the library, and calls `exec()`. The new binary image restores
the connection using the preserved fd and the residual bytes.

## API

### Teardown (old process)

```rust,no_run
# #[cfg(unix)]
# async fn demo(client: freeswitch_esl_tokio::EslClient, mut events: freeswitch_esl_tokio::EslEventStream) -> Result<(), freeswitch_esl_tokio::EslError> {
let handoff = client.teardown_for_reexec().await?;
// Every event already received is in the stream, and dies with this process.
while let Some(item) = events.recv().await {
    // process the event, or handle the error, as the event loop does
    # let _ = item;
}
let (fd, residual, owed) = (handoff.fd(), handoff.residual(), handoff.owed_replies());
# Ok(())
# }
```

Returns a `ReexecHandoff` carrying the raw socket fd, the residual
bytes, and the number of replies the switch still owes for commands
that timed out or were dropped. All three cross `exec()`. The residual
is the start of a message whose headers had not all arrived, usually
empty. After this call:

- The event stream yields what the reader received before it stopped,
  then `None`.
- The connection status is `Disconnected(ReexecTeardown)`.
- The caller must clear `CLOEXEC` on the fd before `exec()`.
- The caller must not drop the `EslClient` (or must `mem::forget` it)
  to keep the fd open through `exec()`.

### Adopt (new process)

```rust,no_run
# use freeswitch_esl_tokio::{EslClient, EslConnectOptions};
# #[cfg(unix)]
# use std::os::fd::FromRawFd;
# #[cfg(unix)]
# async fn demo(fd: i32, residual: Vec<u8>, owed: usize) -> Result<(), Box<dyn std::error::Error>> {
let stream = unsafe { std::net::TcpStream::from_raw_fd(fd) };
stream.set_nonblocking(true)?;
let tokio_stream = tokio::net::TcpStream::from_std(stream)?;
let options = EslConnectOptions::new().with_owed_replies(owed);
let (client, events) = EslClient::adopt_stream_with_options(tokio_stream, &residual, options)?;
# Ok(())
# }
```

Creates a new `EslClient` from an already-authenticated TCP stream.
The parser is pre-seeded with any residual bytes from the previous
process, and the first `owed` replies are routed to the event stream
as `LateReply`.

## Where the reader stops

The ESL wire format is:

```text
[headers]\n\n[body of Content-Length bytes]
```

The parser consumes the headers before the body has arrived. Stopped
there, it would leave a body without its headers, which the next process
cannot parse. So the reader answers a teardown once it has dispatched
every complete message it holds:

- **Between messages** it stops there. A few bytes of the next message's
  headers may have been read: they are the residual.
- **With a body in progress** it reads only the bytes that body lacks,
  dispatches the message, and stops. The residual is empty.

A slot of the event queue is set aside before that body is awaited, so
its message cannot be dropped. With no slot free, teardown is refused.
The wait for the body is 5 seconds in all
(`REEXEC_BOUNDARY_TIMEOUT_MS`); past it teardown is refused, and the
reader keeps the part it has and goes on.

## Which error says the connection survived

- `ReexecRefused { cause }` leaves the connection untouched: the status
  is `Connected`, no event was dropped, and teardown can be called again.
  - `CommandInFlight`: the writer is held, or a reply is due to a command
    sent on it. Wait for the command. One whose future was dropped after
    its write counts until its reply arrives; another teardown or a
    `disconnect()` holds the writer too.
  - `EventQueueFull`: read the `EslEventStream`, then try again. Under
    `EventOverflow::BlockFor` this comes at once from a reader waiting
    for capacity, and its wait goes on with the budget it had left.
  - `BoundaryTimeout`: the body in progress did not arrive in time.
- `ReexecReaderLost` means the connection is over: it ended before or
  during the call (a call after a successful teardown included), the
  event stream was dropped, a clone called `disconnect()` meanwhile,
  which withholds the fd rather than hand out one about to be shut down,
  or a command was dropped mid-write, which leaves the stream unframeable
  and is closed. `is_connection_error()` is true, and the status already
  reads `Disconnected` when the error returns, naming why.

A daemon carries on after the first and exits, or reconnects, after the
second.

Dropping the teardown future before the reader has stopped leaves the
connection running, with nothing lost. Dropped after that, the connection
is over with `ReexecTeardown` and its socket closes with the last
`EslClient`.

## Preconditions

- **No command in flight**, as above.
- **The event stream is still held.** Teardown fails without it and ends
  the connection with `EventStreamDropped`.
- **Owed replies cross the exec.** A command that timed out does not
  block teardown, but the switch still owes its reply.
  `handoff.owed_replies()` counts those not yet arrived when the reader
  stopped; teardown holds the writer, so no command adds to them.
  Passed to `with_owed_replies` on the adopting side, each arrives
  there as `LateReply` under a ticket no command of the new process
  holds, so its result is visible but cannot be paired with the old
  command. Without the count, an owed reply arriving before the new
  process sends anything is an `UnsolicitedReply`, and one arriving
  after its first command is taken as that command's reply, shifting
  every later reply by one. A caller that needs the result itself
  waits for the `LateReply` before tearing down.

## Race Prevention

- **The writer is held** from the in-flight check to the end of
  teardown. A command sent meanwhile waits for it. After a refusal it is
  sent; after a teardown it finds the connection ended and fails with
  `ConnectionClosed` without writing: written, its reply would reach the
  next process with nothing to pair it with.
- **The liveness check** is suspended while teardown runs, so that it
  does not end a connection being handed over.
- **A request comes before a socket read**, so the reader takes nothing
  more off the socket once it sees one.

## Event Subscriptions

FreeSWITCH maintains event subscriptions server-side on the TCP
connection. After `adopt_stream_with_options()`, events subscribed by
the old process arrive immediately without re-subscribing. The caller
must have their event loop ready before calling it, or events
buffered in the kernel's TCP receive buffer will queue up in the
library's event channel.

## Non-Goals

- **Preserving `EslEventStream` across exec.** The mpsc channel is
  process-local. The new process creates a fresh one via
  `adopt_stream_with_options()`. The old connection's options do not
  cross either: a daemon running a non-default queue size or overflow
  policy sets them again in the options it passes there.
- **Automatic reconnection.** The library detects disconnection; the
  caller controls reconnection strategy.
- **Cross-platform support.** `teardown_for_reexec()` is
  `#[cfg(unix)]` only. `adopt_stream_with_options()` works on all
  platforms (it just takes a `TcpStream`).

## Same-Process Testing Caveat

The `examples/reexec_demo.rs` simulates re-exec without actually
calling `exec()`. This introduces two issues that don't exist in
a real re-exec:

1. **Tokio reactor registration.** The old `EslClient` has the fd
   registered with the tokio epoll reactor. `from_raw_fd` on the
   same fd triggers Rust's I/O safety check (double ownership). In
   a real `exec()`, the epoll fd has `CLOEXEC` and is gone.

2. **TCP FIN on drop.** Dropping the `EslClient` drops the
   `OwnedWriteHalf`, which sends a TCP FIN. FreeSWITCH sees EOF
   and sends a disconnect notice. In a real `exec()`,
   `mem::forget(client)` prevents the Drop.

The demo works around both by calling `dup(fd)` to get a clean fd
unknown to the reactor, then `mem::forget(client)` to prevent the
TCP FIN. This leaks the old client's reactor registration (harmless
since the process exits shortly after).

## Usage Flow

```text
SIGUSR2 received:
  // 1. Stop accepting new work
  // 2. Wait for pending commands to complete
  //    On EventQueueFull, read the event stream and call it again
  let handoff = client.teardown_for_reexec().await?;
  let fd = handoff.fd();
  // 3. Process every event left in the stream, up to None
  while let Some(item) = events.recv().await { /* as the event loop does */ }
  // 4. Serialize app state, handoff.residual() and
  //    handoff.owed_replies() to disk/env
  // 5. Clear CLOEXEC on fd
  nix::fcntl::fcntl(unsafe { BorrowedFd::borrow_raw(fd) }, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()))?;
  // 6. mem::forget(client) to keep fd open
  std::mem::forget(client);
  // 7. exec()

New process starts:
  // 1. Read fd, residual and the owed reply count from disk/env
  let stream = unsafe { std::net::TcpStream::from_raw_fd(fd) };
  stream.set_nonblocking(true)?;
  let tokio_stream = tokio::net::TcpStream::from_std(stream)?;
  // 2. Adopt the stream
  let options = EslConnectOptions::new().with_owed_replies(owed);
  let (client, mut events) =
      EslClient::adopt_stream_with_options(tokio_stream, &residual, options)?;
  // 3. Restore app state
  // 4. Enter event loop
```
