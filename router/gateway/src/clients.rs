//! Named clients (`clients[]`, plan `open-webui-to-host-c` WP-1): per-client keys, each
//! accepted only on the listener classes it lists (and, with `sources`, only from a listed
//! CIDR), scoped to providers/ids, recorded in telemetry by name. Absent = today's behaviour.
//! Key values are read from the env by name and never reach an error or a debug rendering.

use serde::Deserialize;
use std::net::IpAddr;

/// The listener class of an accepted connection, from socket metadata only (the connection's
/// local address, `listener_class`), never from a header.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum ListenerClass {
    #[serde(rename = "loopback")]
    Loopback,
    #[serde(rename = "wg")]
    Wg,
    #[serde(rename = "bridge")]
    Bridge,
}

/// The env var naming the bridge listener's address (rendered into
/// `inference-router-bridge.socket` by `install.sh`; the generation reads it from its env file).
pub const BRIDGE_ENV: &str = "INFERENCE_ROUTER_BRIDGE_BIND_ADDRESS";

/// A connection's class by the local address it was accepted on: the bridge address (when
/// configured) is `Bridge`, a loopback address `Loopback`, anything else `Wg` (the only other
/// socket a generation holds).
pub fn listener_class(local: IpAddr, bridge: Option<IpAddr>) -> ListenerClass {
    let ip = local.to_canonical();
    if bridge.is_some_and(|b| b.to_canonical() == ip) {
        ListenerClass::Bridge
    } else if ip.is_loopback() {
        ListenerClass::Loopback
    } else {
        ListenerClass::Wg
    }
}

/// An IPv4 or IPv6 network `addr/prefix`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cidr {
    net: IpAddr,
    prefix: u8,
}

impl Cidr {
    pub fn parse(s: &str) -> Option<Cidr> {
        let (a, p) = s.trim().split_once('/')?;
        let net: IpAddr = a.parse().ok()?;
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || p.len() > 3 {
            return None;
        }
        let prefix: u8 = p.parse().ok()?;
        let max = if net.is_ipv4() { 32 } else { 128 };
        (prefix <= max).then_some(Cidr { net, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        fn masked(v: u128, bits: u32, prefix: u8) -> u128 {
            if prefix == 0 {
                return 0;
            }
            let shift = bits - u32::from(prefix);
            (v >> shift) << shift
        }
        match (self.net, ip.to_canonical()) {
            (IpAddr::V4(n), IpAddr::V4(i)) => {
                masked(u128::from(u32::from(n)), 32, self.prefix)
                    == masked(u128::from(u32::from(i)), 32, self.prefix)
            }
            (IpAddr::V6(n), IpAddr::V6(i)) => {
                masked(u128::from(n), 128, self.prefix) == masked(u128::from(i), 128, self.prefix)
            }
            _ => false,
        }
    }
}

/// One `clients[]` entry as the config file spells it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileClient {
    pub(crate) name: String,
    #[serde(rename = "keyEnv")]
    pub(crate) key_env: String,
    listeners: Vec<ListenerClass>,
    #[serde(default)]
    sources: Vec<String>,
    #[serde(rename = "allowProviders")]
    allow_providers: Option<Vec<String>>,
    #[serde(rename = "allowIds")]
    allow_ids: Option<Vec<String>>,
}

#[derive(Clone)]
pub struct Client {
    pub name: String,
    key: String,
    pub listeners: Vec<ListenerClass>,
    pub sources: Vec<Cidr>,
    /// `None` (with `allow_ids` also `None`) = every provider except caller-OAuth passthrough.
    pub allow_providers: Option<Vec<String>>,
    pub allow_ids: Option<Vec<String>>,
}

impl std::fmt::Debug for Client {
    // The key value never reaches a debug rendering.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("name", &self.name)
            .field("key", &"<set>")
            .field("listeners", &self.listeners)
            .field("sources", &self.sources)
            .field("allow_providers", &self.allow_providers)
            .field("allow_ids", &self.allow_ids)
            .finish()
    }
}

impl Client {
    pub fn key_is(&self, token: &str) -> bool {
        self.key == token
    }

    /// Accepted on a connection of `listener` from `remote` (`None` = unknown: never).
    pub fn admits(&self, listener: Option<ListenerClass>, remote: Option<IpAddr>) -> bool {
        let Some(l) = listener else { return false };
        self.listeners.contains(&l)
            && (self.sources.is_empty()
                || remote.is_some_and(|ip| self.sources.iter().any(|c| c.contains(ip))))
    }

    fn unscoped(&self) -> bool {
        self.allow_providers.is_none() && self.allow_ids.is_none()
    }

    /// The provider `name` is in this client's scope.
    pub fn permits_provider(&self, name: &str) -> bool {
        self.unscoped()
            || self
                .allow_providers
                .iter()
                .flatten()
                .any(|a| a.eq_ignore_ascii_case(name))
    }

    /// The id (`provider/model`, or bare) is in scope: listed in `allowIds`, or its provider
    /// prefix is an allowed provider.
    pub fn permits_id(&self, id: &str) -> bool {
        let id = id.trim();
        if self.allow_ids.iter().flatten().any(|a| a == id) {
            return true;
        }
        match id.split_once('/') {
            Some((p, _)) => self.permits_provider(p),
            None => self.unscoped(),
        }
    }

    /// The one client-scope decision, used by requests and the listing alike (scope only:
    /// never runtime availability or a route-specific refusal).
    pub fn in_scope(&self, r: ScopeRef<'_>) -> bool {
        match r {
            ScopeRef::Local { providers, id } => {
                // A client has no caller OAuth: a passthrough target is never in its scope.
                if providers
                    .iter()
                    .any(|p| p.credential == crate::config::Credential::CallerOauthPassthrough)
                {
                    return false;
                }
                if self.allow_ids.iter().flatten().any(|a| a == id.trim()) {
                    return true;
                }
                if providers.is_empty() {
                    return self.permits_id(id);
                }
                providers.iter().all(|p| self.permits_provider(&p.name))
            }
            ScopeRef::Remote { id, via } => {
                self.permits_id(id) || via.is_some_and(|p| self.permits_provider(p))
            }
        }
    }
}

/// A reference as client scope judges it. `Local`: served here by `providers` (empty = no
/// local target, judged by the id). `Remote`: a peer or chain ref, judged by its id or the
/// carrying chain provider `via` (the remote router enforces its own targets).
pub enum ScopeRef<'a> {
    Local {
        providers: &'a [&'a crate::config::Provider],
        id: &'a str,
    },
    Remote {
        id: &'a str,
        via: Option<&'a str>,
    },
}

/// `clients[]`: unique names, a `keyEnv` no other client, local key or peer shares, known
/// listener classes, valid CIDRs, a set key (`reserved_envs`: the local and peer key vars).
pub(crate) fn parse_clients(
    clients: &[FileClient],
    reserved_envs: &[String],
    env: crate::env::Env,
) -> Result<Vec<Client>, String> {
    let mut out: Vec<Client> = Vec::new();
    for (i, c) in clients.iter().enumerate() {
        let name = c.name.trim().to_string();
        let err = |m: &str| format!("gateway config clients[{i}] ({name}): {m}");
        if name.is_empty() {
            return Err(err("name is empty"));
        }
        if out.iter().any(|o| o.name.eq_ignore_ascii_case(&name)) {
            return Err(err("duplicate client name"));
        }
        let key_env = c.key_env.trim();
        if key_env.is_empty() {
            return Err(err("keyEnv names an environment variable"));
        }
        if reserved_envs.iter().any(|r| r == key_env) {
            return Err(err(&format!(
                "keyEnv {key_env} is the local key or a peer key variable"
            )));
        }
        if clients[..i].iter().any(|o| o.key_env.trim() == key_env) {
            return Err(err(&format!("keyEnv {key_env} is another client's")));
        }
        if c.listeners.is_empty() {
            return Err(err("listeners names at least one of loopback, wg, bridge"));
        }
        let mut sources = Vec::new();
        for s in &c.sources {
            sources.push(Cidr::parse(s).ok_or_else(|| err(&format!("bad CIDR {s:?} in sources")))?);
        }
        let key = crate::env::trimmed(env(key_env))
            .ok_or_else(|| err(&format!("keyEnv {key_env} is unset or empty")))?;
        if out.iter().any(|o| o.key == key) {
            return Err(err("its key equals another client's"));
        }
        let trim_all = |v: &Option<Vec<String>>| {
            v.as_ref()
                .map(|l| l.iter().map(|s| s.trim().to_string()).collect::<Vec<_>>())
        };
        out.push(Client {
            name,
            key,
            listeners: c.listeners.clone(),
            sources,
            allow_providers: trim_all(&c.allow_providers),
            allow_ids: trim_all(&c.allow_ids),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cidr_parse_and_contains() {
        let c = Cidr::parse("198.51.100.0/24").unwrap();
        assert!(c.contains("198.51.100.7".parse().unwrap()));
        assert!(c.contains("::ffff:198.51.100.7".parse().unwrap()));
        assert!(!c.contains("203.0.113.7".parse().unwrap()));
        assert!(Cidr::parse("0.0.0.0/0")
            .unwrap()
            .contains("8.8.8.8".parse().unwrap()));
        assert!(Cidr::parse("fd00::/8")
            .unwrap()
            .contains("fd12::1".parse().unwrap()));
        for bad in [
            "198.51.100.0",
            "198.51.100.0/33",
            "x/8",
            "192.0.2.0/",
            "::/129",
            "1.2.3.4/+8",
        ] {
            assert_eq!(Cidr::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn listener_class_from_local_address() {
        let br: IpAddr = "198.51.100.1".parse().unwrap();
        let class = |a: &str, b| listener_class(a.parse().unwrap(), b);
        assert_eq!(class("127.0.0.1", Some(br)), ListenerClass::Loopback);
        assert_eq!(class("198.51.100.1", Some(br)), ListenerClass::Bridge);
        assert_eq!(class("203.0.113.3", Some(br)), ListenerClass::Wg);
        assert_eq!(class("198.51.100.1", None), ListenerClass::Wg);
    }
}
