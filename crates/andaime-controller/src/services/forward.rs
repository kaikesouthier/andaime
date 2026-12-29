//! The go-between: what arrives from a worker's relay, held against the call, the project and the
//! rules, and passed on with the key.

mod check;
mod client;
mod send;
mod under_way;

pub(super) use client::Client;
pub(super) use under_way::Flights;

use super::counts::Fate;
use super::settings::Service;
use super::{Ready, Services};
use crate::reading::{PAGES, Who};
use andaime_proto::{HELPER_PATH, PLACE_PATH, SERVICE_PATH};
use andaime_store::{ExecRow, ExecState};
use axum::extract::Request;
use axum::http::header::{ALLOW, CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::sync::Arc;

/// Why a request was not passed on, as the caller reads it.
#[derive(Debug)]
pub(super) struct Refusal {
    status: StatusCode,
    /// A word for programs.
    code: &'static str,
    /// What is wrong and what to do about it.
    error: String,
    /// What is allowed, where that is the question.
    allowed: Option<Vec<String>>,
    retry_after: Option<u64>,
}

impl Refusal {
    pub(super) fn new(status: StatusCode, code: &'static str, error: impl Into<String>) -> Self {
        Self { status, code, error: error.into(), allowed: None, retry_after: None }
    }

    pub(super) fn retry_after(self, secs: u64) -> Self {
        Self { retry_after: Some(secs), ..self }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let mut body = json!({"error": self.error, "code": self.code, "from": "andaime"});
        if let (Some(allowed), Some(body)) = (self.allowed, body.as_object_mut()) {
            body.insert("allowed".into(), allowed.into());
        }
        let mut response = answer(self.status, &body);
        if let Some(secs) = self.retry_after {
            response.headers_mut().insert(RETRY_AFTER, HeaderValue::from(secs));
        }
        response
    }
}

/// A short JSON answer of the go-between itself.
fn answer(status: StatusCode, body: &Value) -> Response {
    (status, axum::Json(body)).into_response()
}

impl Services {
    /// Answers a request that arrived on the worker port at [`SERVICE_PATH`], from `worker`.
    pub async fn answer(self: &Arc<Self>, worker: &str, request: Request) -> Response {
        let path = request.uri().path();
        let parts = path.strip_prefix(SERVICE_PATH).and_then(|p| p.strip_prefix('/')).and_then(|p| p.split_once('/'));
        let Some((token, rest)) = parts else {
            return unknown_address().into_response();
        };
        let (name, below) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
        let (token, name, below) = (token.to_owned(), name.to_owned(), below.to_owned());
        // Boxed: with what it passes on it is large, and most of the worker port's requests are not
        // of this kind.
        match Box::pin(self.pass(worker, &token, &name, &below, request)).await {
            Ok(response) => response,
            Err(refusal) => {
                tracing::info!(%worker, service = %name, code = refusal.code, "a service's request was not passed on");
                refusal.into_response()
            }
        }
    }

    async fn pass(
        self: &Arc<Self>,
        worker: &str,
        token: &str,
        name: &str,
        below: &str,
        request: Request,
    ) -> Result<Response, Refusal> {
        let refused = |refusal| {
            self.counts.add(name, Fate::Refused, None);
            Err(refusal)
        };
        let Some(exec_id) = self.tokens.call(token) else { return refused(unknown_address()) };
        // Begun before the call is looked up: whoever finds the call ended from now on sees this
        // request, or this request finds the call ended.
        let flight = self.flights.begin(exec_id);
        let call = match self.open_call(exec_id, worker).await {
            Ok(call) => call,
            Err(refusal) => return refused(refusal),
        };
        let project = self.project_of(exec_id).await.unwrap_or_default();
        if name == PAGES
            && let Some(reader) = self.reading.of(&project)
        {
            let who = Who { project, by: call.requested_by };
            let asked = (request.method(), below, request.uri().query());
            return Ok(reader.answer(&who, token, asked, request.headers()).await);
        }
        let Some(ready) = self.ready.get(name).filter(|r| r.service.projects.contains(&project)) else {
            let names: Vec<&str> = self.of(&project).map(|r| r.service.name.as_str()).collect();
            return refused(Refusal::new(
                StatusCode::NOT_FOUND,
                "no_such_service",
                format!("this project has no service `{name}`; it has: {}", names.join(", ")),
            ));
        };
        let user = Some((call.requested_by.as_str(), project.as_str()));
        let refused = |refusal| {
            self.counts.add(name, Fate::Refused, user);
            Err(refusal)
        };
        if ready.places.lost(exec_id).await {
            return refused(Refusal::new(
                StatusCode::CONFLICT,
                "place_taken_back",
                "this call's worker was away for so long that its place was given back; start again in a new call",
            ));
        }
        if below.strip_prefix('/') == Some(PLACE_PATH) {
            drop(flight);
            return self.place(ready, &call, request.method()).await;
        }
        if below.strip_prefix('/') == Some(HELPER_PATH) {
            return helper(&ready.service).await;
        }
        let method = request.method().clone();
        let checked = match self.check(ready, &call, below, request).await {
            Ok(checked) => checked,
            Err(refusal) if refusal.status.is_server_error() => {
                self.counts.add(name, Fate::Failed, user);
                return Err(refusal);
            }
            Err(refusal) => return refused(refusal),
        };
        let sent = self.send(ready, method, checked, flight).await;
        self.counts.add(name, if sent.is_ok() { Fate::Allowed } else { Fate::Failed }, user);
        sent
    }

    /// The call `exec_id`, if it runs on `worker` now.
    async fn open_call(&self, exec_id: &str, worker: &str) -> Result<ExecRow, Refusal> {
        let row = self.store.exec(exec_id).await.map_err(|e| {
            tracing::warn!(exec = %exec_id, error = %e, "could not read the call of a request to a service");
            Refusal::new(StatusCode::SERVICE_UNAVAILABLE, "try_again", "the call could not be looked up").retry_after(5)
        })?;
        match row {
            Some(row) if row.worker_id == worker && row.state == ExecState::Sent => Ok(row),
            Some(row) if row.worker_id == worker => Err(Refusal::new(
                StatusCode::FORBIDDEN,
                "call_ended",
                "this address was made for a call that has ended; each call gets its own in the variable",
            )),
            _ => Err(unknown_address()),
        }
    }

    /// `GET` or `DELETE` of [`PLACE_PATH`].
    async fn place(&self, ready: &Ready, call: &ExecRow, method: &Method) -> Result<Response, Refusal> {
        let service = &ready.service;
        if service.places.is_empty() {
            let text = format!("`{}` has no places: use it as it is", service.name);
            return Err(Refusal::new(StatusCode::NOT_FOUND, "no_places", text));
        }
        match *method {
            Method::GET if !service.workers.is_empty() && !service.workers.contains(&call.worker_id) => {
                let text = format!(
                    "what is made on `{}` cannot be reached from the worker this command runs on. The machine tries a \
                     test where it can: call `prove`, or `try_test` if you write one",
                    service.name
                );
                self.counts.add(&service.name, Fate::Refused, None);
                Err(Refusal::new(StatusCode::FORBIDDEN, "not_from_here", text))
            }
            Method::GET => {
                let place = ready.places.take(self, service, call).await?;
                Ok(answer(StatusCode::OK, &place))
            }
            Method::DELETE => {
                let given_back = ready.places.give_back(&self.store, &call.id).await?;
                self.flights.ended.notify_one();
                Ok(answer(StatusCode::OK, &json!({"given_back": given_back})))
            }
            _ => {
                let text = format!("{PLACE_PATH} takes GET, for a place, and DELETE, to give it back");
                let mut response = Refusal::new(StatusCode::METHOD_NOT_ALLOWED, "bad_method", text).into_response();
                response.headers_mut().insert(ALLOW, HeaderValue::from_static("GET, DELETE"));
                Ok(response)
            }
        }
    }
}

/// The file that does the usual with `service`, as it is now.
async fn helper(service: &Service) -> Result<Response, Refusal> {
    let Some(file) = &service.helper else {
        let text = format!("`{}` has no ready program: use it by its own interface", service.name);
        return Err(Refusal::new(StatusCode::NOT_FOUND, "no_helper", text));
    };
    let text = tokio::fs::read_to_string(file).await.map_err(|e| {
        tracing::warn!(service = %service.name, file = %file.display(), error = %e, "could not read a service's helper");
        Refusal::new(StatusCode::SERVICE_UNAVAILABLE, "try_again", "the program could not be read").retry_after(30)
    })?;
    Ok(([(CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response())
}

fn unknown_address() -> Refusal {
    Refusal::new(
        StatusCode::FORBIDDEN,
        "unknown_address",
        "this address was not made for a call that runs here; use the one in the variable, as it is now",
    )
}
