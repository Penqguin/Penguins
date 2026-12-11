# Recheck pending requests before responding

Penguins uses live updates to present pending requests and checks a fresh T3 Code snapshot before dispatching an approval or answer. The extra round trip detects requests resolved from another client while the prompt was open.

If the snapshot shows the request has resolved, Penguins reports that outcome. If the snapshot check fails or the request is still pending but temporarily cannot receive a response, Penguins keeps the response available for an explicit retry. T3 Code decides whether to accept the response if the request changes after the check.

If T3 Code does not confirm a response, Penguins reports that delivery is unconfirmed. An explicit retry requires a fresh snapshot showing that the same request is still pending.

The pending request module owns request selection, deferral, revalidation, and response outcomes. The overlay and plain terminal prompt collect input. Esc returns to the Draft and keeps the first request deferred. The user can reopen that request with `/requests` or by attempting to send the Draft. Once the first request resolves, the next pending request can surface.
