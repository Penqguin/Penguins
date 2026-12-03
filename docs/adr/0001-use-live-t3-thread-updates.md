# Use live T3 Code thread updates

Penguins will display assistant replies as they arrive and use T3 Code as the source of thread history. Target the [authenticated thread WebSocket](https://github.com/pingdotgg/t3code/blob/bc0f04da94f64b5e487c598761a43b4cf06b2ac9/packages/contracts/src/rpc.ts#L2269-L2287) because the documented [`t3 thread send --wait` command](https://github.com/pingdotgg/t3code/blob/main/docs/user/outside-agents.md#host-scripts-t3-thread) returns the completed reply. The WebSocket uses first-party contracts, so verify authentication, history replay, and live updates against the chosen T3 Code release before building the client around it.

T3 Code owns the running turn, queued follow-ups, and pending requests across client disconnects. A follow-up integration check should disconnect and reconnect during a turn, confirm queued state, respond to a pending request by its ID, and confirm that an explicit stop reaches T3 Code.

The Rust client uses a read-scoped local session to subscribe to the thread and follows the run ID returned by the CLI. On a transport disconnect, it reconnects once and uses the new snapshot to catch up. Verified on v0.1.13 with both new and existing threads. A forced TCP disconnect during a reply recovered without repeating text.
