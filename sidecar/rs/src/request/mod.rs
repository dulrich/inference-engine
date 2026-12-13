//! Phase 1 of the request path: what IS this request, and what should happen to
//! the session it names?
//!
//!   Request::parse()     the body parsed once into typed form (malformed shapes are a 400)
//!   normalize_request()  the typed request read once into the view every later phase uses
//!   request_token()      that view's IDENTITY — the digest that decides join vs supersede
//!   disposition_of()     the ONE decision site: replay | join | drive(+supersedes)

mod digest;
mod disposition;
mod identity;
mod wire;

pub use crate::images::*;
pub use crate::turn_input::*;
pub use digest::*;
pub use disposition::*;
pub use identity::*;
pub use wire::*;
