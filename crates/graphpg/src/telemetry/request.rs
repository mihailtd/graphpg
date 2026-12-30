//! What a write tells PostgreSQL about the request it belongs to: `request.id` and
//! `request.traceparent`, settings of its transaction as `request.jwt.claims` is (and
//! `request.user`, see [`for_write`](crate::server::AuthSessionContext::for_write)). A trigger
//! can so record which request, and which trace, made a change.
use std::future::Future;

/// Longer request ids are the client's text rather than an id: not passed on.
const MAX_ID: usize = 200;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RequestContext {
    /// The `x-request-id`, of the client or made here.
    pub id: String,
    /// The W3C `traceparent` the client sent, used when no traces are recorded here.
    pub traceparent: Option<String>,
}

tokio::task_local! {
    static CURRENT: RequestContext;
}

impl RequestContext {
    /// Runs `future` as a part of this request.
    pub fn scope<F: Future>(self, future: F) -> impl Future<Output = F::Output> {
        CURRENT.scope(self, future)
    }

    fn settings(self, active: Option<String>) -> Vec<(String, String)> {
        let id = Some(self.id).filter(|id| !id.is_empty() && id.len() <= MAX_ID);
        let trace = active.or(self.traceparent.filter(|value| is_traceparent(value)));
        [("request.id", id), ("request.traceparent", trace)]
            .into_iter()
            .filter_map(|(name, value)| Some((name.to_string(), value?)))
            .collect()
    }
}

/// `future` as a part of the request this is called in, for a task of its own (`tokio::spawn`).
pub fn carry<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let context = CURRENT.try_with(RequestContext::clone).unwrap_or_default();
    context.scope(future)
}

/// The settings of a write's transaction; none outside a request.
pub fn settings() -> Vec<(String, String)> {
    #[cfg(feature = "otel")]
    let active = super::otel::traceparent();
    #[cfg(not(feature = "otel"))]
    let active = None;
    CURRENT
        .try_with(RequestContext::clone)
        .unwrap_or_default()
        .settings(active)
}

/// Whether `value` is a `traceparent` of version 00: `00-<32 hex>-<16 hex>-<2 hex>`, ids not zero.
pub fn is_traceparent(value: &str) -> bool {
    let parts: Vec<&str> = value.split('-').collect();
    let hex = |part: &str, length: usize| {
        part.len() == length && part.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let id = |part: &str, length: usize| hex(part, length) && part.bytes().any(|b| b != b'0');
    matches!(parts[..], ["00", trace, span, flags]
        if id(trace, 32) && id(span, 16) && hex(flags, 2))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TRACE: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

    #[test]
    fn knows_a_traceparent() {
        assert!(is_traceparent(TRACE));
        for other in [
            "",
            "x",
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01",
            "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01-x",
        ] {
            assert!(!is_traceparent(other), "{other}");
        }
    }

    #[test]
    fn the_trace_recorded_here_wins_and_nonsense_is_left_out() {
        let context = |id: &str, trace: &str| RequestContext {
            id: id.into(),
            traceparent: Some(trace.into()),
        };
        let pair = |name: &str, value: &str| (name.to_string(), value.to_string());
        assert_eq!(
            context("a", TRACE).settings(None),
            [pair("request.id", "a"), pair("request.traceparent", TRACE)]
        );
        assert_eq!(
            context("", TRACE).settings(Some("mine".into())),
            [pair("request.traceparent", "mine")]
        );
        assert!(context(&"x".repeat(201), "y").settings(None).is_empty());
    }

    #[tokio::test]
    async fn a_task_of_the_request_belongs_to_it() {
        let context = RequestContext {
            id: "a".into(),
            traceparent: None,
        };
        let of_task = context.scope(async { tokio::spawn(carry(async { settings() })).await });
        assert_eq!(of_task.await.unwrap()[0].1, "a");
        assert!(settings().is_empty());
    }
}
