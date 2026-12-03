use super::{Request, RequestSnapshot, RequestState, Response};
use crate::live::DispatchError;
use crate::t3::Result;
use std::collections::BTreeMap;

#[derive(Default)]
pub(crate) struct PendingRequests {
    deferred: BTreeMap<String, DeferredRequest>,
}

struct DeferredRequest {
    id: String,
    response: Option<Response>,
}

#[derive(Clone, Copy)]
pub(crate) enum RequestTrigger {
    Automatic,
    Explicit,
    Send,
}

pub(crate) enum ResponseOutcome {
    Accepted,
    Resolved,
    CheckFailed(Box<dyn std::error::Error>),
    SendFailed(DispatchError),
}

pub(crate) struct Selection {
    pub request: Option<Request>,
    pub resolved: Option<String>,
}

impl PendingRequests {
    pub fn current<'a>(&self, thread: &str, requests: &'a [Request]) -> Option<&'a Request> {
        self.deferred
            .get(thread)
            .and_then(|deferred| requests.iter().find(|request| request.id() == deferred.id))
            .or_else(|| requests.first())
    }

    pub fn automatic<'a>(&self, thread: &str, requests: &'a [Request]) -> Option<&'a Request> {
        self.current(thread, requests).filter(|request| {
            self.deferred
                .get(thread)
                .is_none_or(|deferred| deferred.id != request.id())
        })
    }

    pub fn select(
        &mut self,
        thread: &str,
        live: &[Request],
        trigger: RequestTrigger,
        snapshot: impl FnOnce(&str) -> Result<RequestSnapshot>,
    ) -> Result<Selection> {
        let current = self.current(thread, live);
        let recheck_deferred = self.deferred.get(thread).is_some_and(|deferred| {
            deferred.response.is_some() || current.is_none_or(|request| request.id() != deferred.id)
        });
        let refresh = match trigger {
            RequestTrigger::Automatic => {
                return Ok(Selection {
                    request: self.automatic(thread, live).cloned(),
                    resolved: None,
                });
            }
            RequestTrigger::Explicit => current.is_none() || recheck_deferred,
            RequestTrigger::Send => recheck_deferred,
        };
        if !refresh {
            return Ok(Selection {
                request: current.cloned(),
                resolved: None,
            });
        }

        let snapshot = snapshot(thread)?;
        let mut resolved = None;
        if let Some(deferred) = self.deferred.get(thread) {
            match snapshot.state(&deferred.id) {
                RequestState::Resolved => {
                    resolved = self.deferred.remove(thread).map(|request| request.id)
                }
                RequestState::Unavailable => return Err(UNAVAILABLE.into()),
                RequestState::Ready => {
                    let request = snapshot
                        .requests
                        .iter()
                        .chain(live)
                        .find(|request| request.id() == deferred.id)
                        .ok_or("T3 Code's snapshot omitted details for the deferred request.")?;
                    return Ok(Selection {
                        request: Some(request.clone()),
                        resolved: None,
                    });
                }
            }
        }
        Ok(Selection {
            request: snapshot.requests.into_iter().next(),
            resolved,
        })
    }

    pub fn defer(&mut self, thread: &str, id: &str) {
        if self
            .deferred
            .get(thread)
            .is_none_or(|deferred| deferred.id != id)
        {
            self.remember(thread, id, None);
        }
    }

    pub fn saved_response(&self, thread: &str, id: &str) -> Option<&Response> {
        self.deferred
            .get(thread)
            .filter(|deferred| deferred.id == id)?
            .response
            .as_ref()
    }

    pub fn respond(
        &mut self,
        thread: &str,
        id: &str,
        response: Response,
        snapshot: impl FnOnce(&str) -> Result<RequestSnapshot>,
        dispatch: impl FnOnce(&str, &str, Response) -> std::result::Result<(), DispatchError>,
    ) -> ResponseOutcome {
        let state = match snapshot(thread).map(|snapshot| snapshot.state(id)) {
            Ok(state) => state,
            Err(error) => {
                self.remember(thread, id, Some(response));
                return ResponseOutcome::CheckFailed(error);
            }
        };
        match state {
            RequestState::Resolved => {
                self.clear(thread, id);
                return ResponseOutcome::Resolved;
            }
            RequestState::Unavailable => {
                self.remember(thread, id, Some(response));
                return ResponseOutcome::CheckFailed(UNAVAILABLE.into());
            }
            RequestState::Ready => {}
        }

        match dispatch(thread, id, response.clone()) {
            Ok(()) => {
                self.clear(thread, id);
                ResponseOutcome::Accepted
            }
            Err(error) => {
                let saved = (!matches!(error, DispatchError::Rejected(_))).then_some(response);
                self.remember(thread, id, saved);
                ResponseOutcome::SendFailed(error)
            }
        }
    }

    fn remember(&mut self, thread: &str, id: &str, response: Option<Response>) {
        self.deferred.insert(
            thread.into(),
            DeferredRequest {
                id: id.into(),
                response,
            },
        );
    }

    fn clear(&mut self, thread: &str, id: &str) {
        if self
            .deferred
            .get(thread)
            .is_some_and(|deferred| deferred.id == id)
        {
            self.deferred.remove(thread);
        }
    }
}

const UNAVAILABLE: &str =
    "The request is still pending but T3 Code cannot accept a response for it.";

#[cfg(test)]
mod tests {
    use super::*;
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
        assert!(pending.deferred.is_empty());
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
}
