---
status: proposed
---

# Reconcile uncertain Turn delivery before retrying

An Environment can accept a message just before the connection drops, so replaying it can start duplicate work. The Hub should refresh the Thread and resolve delivery using a stable acknowledgement or correlated event, keeping ambiguous sends visible for explicit user review even when identical text appears in the Transcript. This trades automatic recovery for user control when the Environment cannot prove receipt.

## State transitions

Apply the same contract to immediate sends and queued follow-ups. A failure known to precede writing leaves editable text. An authoritative rejection shows the reason. Once a write may have reached T3, a timeout or lost connection becomes EnvironmentError::Unconfirmed. Preserve the original text separately from subsequent edits and identify its Environment and Thread.

On reconnect the Hub refreshes the Thread before resolving the send. Match only a server acknowledgement or a correlated event for that operation. If the protocol supplies no stable correlation, keep the warning visible. A retry requires explicit user action acknowledging possible duplication. Dismissing a warning never cancels a Turn.

## Acceptance

Inject disconnects before write, after acceptance and during streaming in env_transport_errors and env_rpc. Count server mutations across reconnects, including two equal prompts with different IDs. Assert zero automatic retries, one visible entry per confirmed ID and no loss of newer text. Recheck Pending requests separately under ADR 0003.
