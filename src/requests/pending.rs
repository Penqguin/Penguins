//! Pending request selection, per-request deferral, and ADR-0003 recheck-before-respond.
//!
//! # Invariants (ADR-0003)
//! - A deferred request stays pinned at the front for its thread until resolved elsewhere
//!   or answered, without popping up automatically while the user edits their Draft.
//! - Every [`PendingRequests::respond`] call fetches a fresh [`RequestSnapshot`] first:
//!   resolved requests are never dispatched; snapshot failures or unavailable requests
//!   preserve the user's response for explicit retry; unconfirmed dispatches require a
//!   new fresh snapshot check before retrying.

use super::{DispatchError, Request, RequestSnapshot, RequestState, Response};
use crate::t3::Result;
use std::collections::BTreeMap;

#[derive(Default)]
pub struct PendingRequests {
    deferred: BTreeMap<String, DeferredRequest>,
}

struct DeferredRequest {
    id: String,
    response: Option<Response>,
}

#[derive(Clone, Copy)]
pub enum RequestTrigger {
    Automatic,
    Explicit,
    Send,
}

pub enum ResponseOutcome {
    Accepted,
    Resolved,
    CheckFailed(Box<dyn std::error::Error>),
    SendFailed(DispatchError),
}

pub struct Selection {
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

    pub fn has_deferred(&self) -> bool {
        !self.deferred.is_empty()
    }

    pub fn remember(&mut self, thread: &str, id: &str, response: Option<Response>) {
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
