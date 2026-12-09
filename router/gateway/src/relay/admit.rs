//! Who is asking: the connection source, auth by key and source, the peer cap and the hold that
//! keeps a cap slot until the response body ends.

use super::reply::{error_body, json_response, typed_error};
use crate::app::AppState;
use crate::auth::{self, Caller};
use crate::peers::{Permit, CAP_CODE, HOP_HEADER};
use axum::body::Body;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::FromRequestParts;
use axum::http::{HeaderMap, HeaderValue};
use axum::response::Response;

/// The accepted connection's peer and local address, from the socket (`app::service` attaches
/// them as `ConnectInfo`); never from a request header. `None` when served without connect info.
pub struct Source(Option<crate::app::PeerAddr>);

impl<S: Send + Sync> FromRequestParts<S> for Source {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Source(
            parts
                .extensions
                .get::<ConnectInfo<crate::app::PeerAddr>>()
                .map(|c| c.0),
        ))
    }
}

/// An authenticated request: who it is, whether it carries the hop mark, and (for a peer
/// inference request) its cap slot, held until the response body ends or is dropped.
pub(crate) struct Admitted {
    pub(crate) caller: Caller,
    pub(crate) marked: bool,
    pub(crate) permit: Option<Permit>,
}

/// Auth by key and connection source; `Err` is the finished 401.
#[allow(clippy::result_large_err)]
pub(crate) fn authenticate(
    st: &AppState,
    headers: &HeaderMap,
    src: &Source,
) -> Result<Caller, Response> {
    let conn = auth::Conn {
        loopback: src.0.map(|a| (st.seams.is_loopback)(a.remote.ip())),
        listener: src
            .0
            .and_then(|a| a.local)
            .map(|l| crate::clients::listener_class(l.ip(), st.settings.bridge_address)),
        remote: src.0.map(|a| a.remote.ip()),
    };
    auth::classify_conn(&st.settings, &st.peers, headers, conn)
        .map_err(|m| json_response(401, &error_body(&m)))
}

/// Auth, then the peer cap for a peer-key inference request (503 `peer_cap`, retryable).
#[allow(clippy::result_large_err)]
pub(crate) fn admit(
    st: &AppState,
    headers: &HeaderMap,
    src: &Source,
) -> Result<Admitted, Response> {
    let caller = authenticate(st, headers, src)?;
    let permit = match caller {
        Caller::Local | Caller::Client(_) => None,
        Caller::Peer(_) => match st.peers.try_acquire() {
            Some(p) => Some(p),
            None => {
                let b = typed_error(
                    "This node's peer concurrency cap is reached; try another node.",
                    "overloaded_error",
                    Some(CAP_CODE),
                );
                let mut r = json_response(503, &b);
                r.headers_mut()
                    .insert("retry-after", HeaderValue::from_static("1"));
                return Err(r);
            }
        },
    };
    Ok(Admitted {
        caller,
        marked: headers.contains_key(HOP_HEADER),
        permit,
    })
}

/// Keep the cap slot until the response body finishes or the client goes away.
pub(crate) fn hold(r: Response, permit: Option<Permit>) -> Response {
    let Some(permit) = permit else {
        return r;
    };
    let (parts, body) = r.into_parts();
    let stream = futures_util::StreamExt::map(body.into_data_stream(), move |c| {
        let _held = &permit;
        c
    });
    Response::from_parts(parts, Body::from_stream(stream))
}
