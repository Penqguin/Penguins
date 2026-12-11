use penguins::requests::{
    DispatchError, PendingRequests, Request, RequestSnapshot, RequestState, RequestTrigger,
    Requests, Response, ResponseOutcome,
};
use serde_json::{Value, json};
use std::cell::Cell;

const THREAD: &str = "thread";

fn request(id: &str) -> Request {
    Request::ApprovalRequest {
        id: id.into(),
        kind: "command".into(),
        prompt: None,
        reason: None,
        options: None,
    }
}

fn snapshot(requests: Vec<Request>) -> RequestSnapshot {
    RequestSnapshot {
        states: requests
            .iter()
            .map(|request| (request.id().to_owned(), RequestState::Ready))
            .collect(),
        requests,
    }
}

#[test]
fn snapshot_reports_runtime_state_even_when_request_details_are_missing() {
    let frame = |states| {
        json!({
            "kind": "snapshot",
            "projection": { "runtimeRequests": states, "turnItems": [] }
        })
    };
    let snapshot = Requests::snapshot(&frame(json!([
        {"id": "ready", "status": "pending", "responseCapability": {"type": "live"}},
        {"id": "unavailable", "status": "pending", "responseCapability": {"type": "none"}}
    ])))
    .unwrap();
    assert!(snapshot.requests.is_empty());
    assert!(snapshot.state("ready") == RequestState::Ready);
    assert!(snapshot.state("unavailable") == RequestState::Unavailable);
    assert!(snapshot.state("absent") == RequestState::Resolved);
    assert!(Requests::snapshot(&frame(Value::Null)).is_err());
}

#[test]
fn a_request_needs_both_details_and_a_pending_runtime_state() {
    let mut requests = Requests::default();
    let event = |kind, payload| json!({"kind":"event", "event":{"type":kind, "payload":payload}});
    let state = |status| {
        event(
            "runtime-request.updated",
            json!({
                "id":"req", "status":status, "responseCapability":{"type":"live"}
            }),
        )
    };
    let item = event(
        "turn-item.updated",
        json!({
            "type":"approval_request", "requestId":"req", "requestKind":"command", "prompt":"Check",
        }),
    );
    assert!(requests.update(&item).unwrap().is_empty());
    assert_eq!(requests.update(&state("pending")).unwrap()[0].id(), "req");
    assert!(requests.update(&state("resolved")).unwrap().is_empty());
    assert!(requests.update(&item).unwrap().is_empty());
}

#[test]
fn deferring_keeps_the_same_request_at_the_front_until_it_resolves() {
    let mut pending = PendingRequests::default();
    let first = request("first");
    let next = request("earlier-id");
    pending.defer(THREAD, first.id());

    let requests = [next.clone(), first.clone()];
    assert_eq!(pending.current(THREAD, &requests), Some(&first));
    assert!(pending.automatic(THREAD, &requests).is_none());
    assert_eq!(
        pending.automatic(THREAD, std::slice::from_ref(&next)),
        Some(&next)
    );
    assert_eq!(
        pending
            .select(THREAD, &[], RequestTrigger::Send, |_| Ok(snapshot(vec![
                first.clone()
            ])))
            .unwrap()
            .request,
        Some(first)
    );
}

#[test]
fn a_request_resolved_elsewhere_is_never_dispatched() {
    let mut pending = PendingRequests::default();
    let first = request("first");
    pending.defer(THREAD, first.id());
    let outcome = pending.respond(
        THREAD,
        first.id(),
        Response::Decision("accept".into()),
        |_| Ok(snapshot(vec![request("next")])),
        |_, _, _| panic!("resolved request must not dispatch"),
    );
    assert!(matches!(outcome, ResponseOutcome::Resolved));
    assert_eq!(
        pending.automatic(THREAD, &[request("next")]).unwrap().id(),
        "next"
    );
}

#[test]
fn a_failed_snapshot_check_preserves_the_response_without_sending() {
    let mut pending = PendingRequests::default();
    let first = request("first");
    let response = Response::Decision("accept".into());
    let outcome = pending.respond(
        THREAD,
        first.id(),
        response.clone(),
        |_| Err("snapshot unavailable".into()),
        |_, _, _| panic!("failed snapshot must not dispatch"),
    );
    assert!(matches!(outcome, ResponseOutcome::CheckFailed(_)));
    assert_eq!(pending.saved_response(THREAD, first.id()), Some(&response));
    assert!(pending.automatic(THREAD, &[first]).is_none());
}

#[test]
fn a_pending_request_that_cannot_accept_a_response_stays_deferred() {
    let mut pending = PendingRequests::default();
    let first = request("first");
    let response = Response::Decision("accept".into());
    let outcome = pending.respond(
        THREAD,
        first.id(),
        response.clone(),
        |_| {
            Ok(RequestSnapshot {
                requests: vec![],
                states: [(first.id().into(), RequestState::Unavailable)].into(),
            })
        },
        |_, _, _| panic!("unavailable request must not dispatch"),
    );
    assert!(matches!(outcome, ResponseOutcome::CheckFailed(_)));
    assert_eq!(pending.saved_response(THREAD, first.id()), Some(&response));
    assert!(pending.automatic(THREAD, &[first]).is_none());
}

#[test]
fn unrelated_missing_details_do_not_block_response_to_the_selected_request() {
    let mut pending = PendingRequests::default();
    let first = request("first");
    pending.defer(THREAD, first.id());
    let response = Response::Decision("accept".into());
    let outcome = pending.respond(
        THREAD,
        first.id(),
        response.clone(),
        |_| {
            Ok(RequestSnapshot {
                requests: vec![first.clone()],
                states: [
                    (first.id().into(), RequestState::Ready),
                    ("unrendered".into(), RequestState::Ready),
                ]
                .into(),
            })
        },
        |_, id, sent| {
            assert_eq!(id, first.id());
            assert_eq!(sent, response);
            Ok(())
        },
    );
    assert!(matches!(outcome, ResponseOutcome::Accepted));
    assert!(!pending.has_deferred());
}

#[test]
fn an_unconfirmed_response_requires_a_new_check_before_explicit_retry() {
    let mut pending = PendingRequests::default();
    let first = request("first");
    let response = Response::Decision("accept".into());
    let checked = Cell::new(false);
    let outcome = pending.respond(
        THREAD,
        first.id(),
        response.clone(),
        |_| {
            checked.set(true);
            Ok(snapshot(vec![first.clone()]))
        },
        |thread, id, sent| {
            assert!(checked.get());
            assert_eq!(thread, THREAD);
            assert_eq!(id, first.id());
            assert_eq!(sent, response);
            Err(DispatchError::Unconfirmed("connection lost".into()))
        },
    );
    assert!(matches!(
        outcome,
        ResponseOutcome::SendFailed(DispatchError::Unconfirmed(_))
    ));
    assert!(
        pending
            .automatic(THREAD, std::slice::from_ref(&first))
            .is_none()
    );

    let saved = pending.saved_response(THREAD, first.id()).unwrap().clone();
    assert_eq!(saved, response);
    let outcome = pending.respond(
        THREAD,
        first.id(),
        saved,
        |_| Ok(snapshot(vec![request("next")])),
        |_, _, _| panic!("retry must not target a different pending request"),
    );
    assert!(matches!(outcome, ResponseOutcome::Resolved));
    assert!(pending.saved_response(THREAD, first.id()).is_none());
}

#[test]
fn reopening_a_saved_response_checks_fresh_state_even_when_live_cache_still_shows_it() {
    let mut pending = PendingRequests::default();
    let first = request("first");
    pending.remember(
        THREAD,
        first.id(),
        Some(Response::Decision("accept".into())),
    );
    let next = request("next");
    let selection = pending
        .select(
            THREAD,
            std::slice::from_ref(&first),
            RequestTrigger::Explicit,
            |_| Ok(snapshot(vec![next.clone()])),
        )
        .unwrap();
    assert_eq!(selection.resolved.as_deref(), Some(first.id()));
    assert_eq!(selection.request, Some(next));
    assert!(pending.saved_response(THREAD, first.id()).is_none());
}
