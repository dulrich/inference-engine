//! Static gateway-key client auth, always on. One header, `x-gateway-key`, whose raw value is
//! compared whole against `AUTH_STATIC_API_KEYS`; no other header is consulted for it, so the
//! `authorization` OAuth bearer is never mistaken for the gateway key. A named client key
//! (`crate::clients`) is the one exception: it is also read from `Authorization: Bearer` when
//! `x-gateway-key` is absent, and only ever matched against client keys.

use crate::clients::ListenerClass;
use axum::http::HeaderMap;

pub const HEADER: &str = "x-gateway-key";

/// `Bearer <token>` (case-insensitive scheme, whitespace-separated), trimmed. Used for the
/// OAuth passthrough, never for the gateway key.
pub fn bearer(value: &str) -> Option<&str> {
    let (scheme, rest) = value.split_at_checked(6)?;
    if !scheme.eq_ignore_ascii_case("bearer") || !rest.starts_with(char::is_whitespace) {
        return None;
    }
    Some(rest.trim()).filter(|t| !t.is_empty())
}

/// Who a request authenticated as. The connection source comes from the accepted socket's
/// peer address (`app` attaches it), never from a header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caller {
    /// A local-client key (`gateway_keys`).
    Local,
    /// Peer `i`'s inbound key (`Settings::peers[i]`).
    Peer(usize),
    /// Named client `i` (`Settings::clients[i]`).
    Client(usize),
}

/// What the accepted socket says about a connection: whether its peer address is loopback,
/// the listener class it was accepted on and its peer IP (`None` = unknown).
#[derive(Clone, Copy, Debug, Default)]
pub struct Conn {
    pub loopback: Option<bool>,
    pub listener: Option<ListenerClass>,
    pub remote: Option<std::net::IpAddr>,
}

const WRONG_LISTENER: &str = "This key is not accepted on this listener.";

/// Classify by key and connection source (`loopback`: `None` = unknown, which accepts no peer
/// key and a local key only where off-loopback local keys are allowed). A peer key is accepted
/// only off loopback; a local key on loopback always and off loopback per the switch.
pub fn classify(
    settings: &crate::config::Settings,
    peers: &crate::peers::Peers,
    headers: &HeaderMap,
    loopback: Option<bool>,
) -> Result<Caller, String> {
    let conn = Conn {
        loopback,
        ..Conn::default()
    };
    classify_conn(settings, peers, headers, conn)
}

/// `classify` with the listener class and source. The bridge listener accepts named client
/// keys only (a local or peer key there is 401); a client key authenticates only on a listed
/// listener class and, with `sources`, from a listed CIDR. On every other listener the local
/// and peer rules are `classify`'s, unchanged.
pub fn classify_conn(
    settings: &crate::config::Settings,
    peers: &crate::peers::Peers,
    headers: &HeaderMap,
    conn: Conn,
) -> Result<Caller, String> {
    let client = |token: &str| -> Option<Result<Caller, String>> {
        let i = settings.clients.iter().position(|c| c.key_is(token))?;
        Some(if settings.clients[i].admits(conn.listener, conn.remote) {
            Ok(Caller::Client(i))
        } else {
            Err(WRONG_LISTENER.into())
        })
    };
    let bridge = conn.listener == Some(ListenerClass::Bridge);
    let loopback = conn.loopback;
    let Some(token) = headers
        .get(HEADER)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
    else {
        // Bearer-only: checked against client keys alone, never the local or a peer key.
        let bearer_client = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(bearer)
            .and_then(client);
        return bearer_client
            .unwrap_or_else(|| Err(format!("Missing auth token header: {HEADER}")));
    };
    if settings.gateway_keys.iter().any(|k| k == token) {
        return if bridge {
            Err(WRONG_LISTENER.into())
        } else if loopback == Some(true) || settings.local_key_off_loopback {
            Ok(Caller::Local)
        } else {
            Err("This key is not accepted on a non-loopback connection.".into())
        };
    }
    if let Some(r) = client(token) {
        return r;
    }
    match peers.by_inbound_key(token) {
        Some(_) if bridge => Err(WRONG_LISTENER.into()),
        Some(i) if loopback == Some(false) => Ok(Caller::Peer(i)),
        Some(_) => Err("A peer key is not accepted on a loopback connection.".into()),
        None => Err("Invalid API key.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hdrs(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.insert(*k, v.parse().unwrap());
        }
        h
    }

    #[test]
    fn raw_x_gateway_key_only() {
        let text = include_str!("../../test/fixtures/gateway.config.fixture.json");
        let env = |k: &str| (k == "AUTH_STATIC_API_KEYS").then(|| "gk".to_string());
        let s = crate::config::from_json(&serde_json::from_str(text).unwrap(), &env).unwrap();
        let peers = crate::peers::Peers::new(vec![], Default::default(), None);
        let check = |h: &HeaderMap| classify(&s, &peers, h, Some(true));
        let missing = Err("Missing auth token header: x-gateway-key".to_string());
        let invalid = Err("Invalid API key.".to_string());
        assert_eq!(check(&hdrs(&[])), missing);
        assert_eq!(check(&hdrs(&[("x-gateway-key", "gk")])), Ok(Caller::Local));
        assert_eq!(check(&hdrs(&[("x-gateway-key", "nope")])), invalid);
        // The raw value is compared whole: a Bearer form is not unwrapped.
        assert_eq!(check(&hdrs(&[("x-gateway-key", "Bearer gk")])), invalid);
        assert_eq!(
            check(&hdrs(&[
                ("x-gateway-key", "gk"),
                ("authorization", "Bearer oauth")
            ])),
            Ok(Caller::Local)
        );
        // A valid key in any other header is not read.
        for (h, v) in [
            ("authorization", "Bearer gk"),
            ("authorization", "gk"),
            ("x-api-key", "gk"),
            ("api-key", "gk"),
            ("x-goog-api-key", "gk"),
            ("x-mcp-key", "gk"),
            ("x-codex-access-token", "gk"),
        ] {
            assert_eq!(check(&hdrs(&[(h, v)])), missing, "{h}");
        }
    }
}
