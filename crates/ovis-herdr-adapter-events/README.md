# ovis-herdr-adapter-events

1:1 Rust port of Ovis `v0.5.16` `server/herdr-core/core-model.ts`, `event-stream.ts`, and `adapter.ts` Part 2 (event stream consumption, `events.subscribe`, `ConnectionState` backpressure/teardown, and `HerdrCoreAdapterFacade` / `start_herdr_core_adapter`), pruned to the 9 supported engines (`agy`, `claude`, `codex`, `grok`, `kimi`, `omp`, `opencode`, `pi`, `zcode`).

## What It Does
- Translates `hc` snapshots and incremental `HcEvent` streams into ordered `CoreChange` records (`CoreModel::seed`, `CoreModel::event`), including early-event buffering, `herdr.seen` / `firstTurn` status resolution, `agy` plan-review handling, and `holder_lost` / `layout` detection.
- Reads newline-delimited `hc` event frames with a 4 MiB line cap (`EVENT_LINE_BYTES`) and UTF-8 split-chunk safety via `ovis-herdr-core-proto::LineReader` (`EventStream`, `open_event_stream`).
- Manages per-client `ConnectionState` framing, FIFO backpressure queues (`send`/`flush`), non-swallowed write errors, and leak-free disconnect cleanup.
- Aggregates `ovis-herdr-adapter-core` (`AdapterCore`, `PanePlaces`, `OpenCodeSessionTracker`, `SeenMarker`) behind `HerdrCoreAdapterFacade` and `start_herdr_core_adapter`.

## What It Does Not Do
- Does not spawn OS processes, bind async event loops, or manage remote SSH transports.
- Does not support pruned non-9 engines (`hermes`, `dsh`, `kiro`, `letta`, `cmd`, `devin`, `omo*`, `muse`, `copilot`, `gjc`).

## Inputs, Outputs & Prerequisites
- **Inputs**: `hc` snapshot terminal JSON records, raw byte chunks from `hc` event streams and client sockets, injectable `AdapterRuntimeClient` / `SocketSink` / `SocketProbe` traits.
- **Outputs**: Ordered `Vec<CoreChange>`, `Vec<EventStreamSignal>`, newline-delimited JSON frames written to `SocketSink`, and `HerdrCoreAdapterFacade`.
- **Prerequisites**: Rust `1.94.1+`, workspace dependencies (`ovis-herdr-adapter-core`, `ovis-herdr-core-proto`, `ovis-herdr-client`, `ovis-herdr-layout`, `ovis-agent-rules`).

## Error List (`AdapterEventsError`)
- `Core(AdapterCoreError)` / `Adapter(AdapterError)` / `Hc(HcError)`: command, protocol, or `hc` RPC failures.
- `EventLineTooLong { limit, observed }`: incoming `hc` line exceeded `EVENT_LINE_BYTES`.
- `InvalidEventFrame { detail }` / `StreamClosed`: malformed frame or stream EOF requiring resync.
- `SocketAlreadyListening { socket_path }`: another Ovis adapter is already listening on the socket path.
- `WriteFailed { detail }` / `Io(std::io::Error)` / `Json(serde_json::Error)`: transport write or serialization errors.

## Minimal Example

```rust
use ovis_herdr_adapter_events::{
    CoreChange, CoreHost, CoreModel, EventStream, EventStreamSignal, NoopCoreModelCallbacks,
};
use serde_json::json;

let mut stream = EventStream::new();
let signals = stream.feed(
    b"{\"method\":\"event\",\"params\":{\"seq\":2,\"type\":\"status\",\"terminal\":\"t1\",\"data\":{\"status\":{\"app\":\"claude-code\",\"state\":\"working\"}}}}\n",
);
let event = signals.into_iter().find_map(|s| match s {
    EventStreamSignal::Event { event, .. } => Some(event),
    _ => None,
});
assert!(event.is_some());

let mut model = CoreModel::new(CoreHost::Linux);
let mut cb = NoopCoreModelCallbacks::new();
let _ = model.seed(&[json!({"address": "t1", "turn": 1})], &mut cb);
if let Some(ev) = event {
    let changes = model.event(ev, &mut cb);
    assert!(matches!(
        changes.as_slice(),
        [CoreChange::Status { terminal, shown, agent, .. }]
            if terminal == "t1" && shown == "working" && agent.as_deref() == Some("claude")
    ));
}
```
