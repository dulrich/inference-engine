//! The one decision site: replay | join | drive(+supersedes).

use super::*;
use crate::session::Session;

// ------------------------------------------------------------- disposition ----

pub enum Disposition<'a> {
    Replay {
        outcome: &'a crate::session::LastOutcome,
    },
    Join {
        owner: &'a crate::session::OwnerTok,
    },
    Drive {
        supersedes: Option<&'a crate::session::OwnerTok>,
    },
}

/// THE decision: replay (straggler retry of the completed turn), join (byte-equal undecorated
/// twin of the driving request), or drive (superseding any owner).
pub fn disposition_of<'a>(sess: &'a Session, token: &Token) -> Disposition<'a> {
    if sess.owner.is_none() {
        if let Some(lo) = &sess.last_outcome {
            let straggler = !sess.turn_open
                && sess.parked.is_empty()
                && !token.tool_result_ids.is_empty()
                && token.digest == lo.digest
                && token
                    .tool_result_ids
                    .iter()
                    .all(|id| sess.delivered.contains(id));
            if straggler {
                return Disposition::Replay { outcome: lo };
            }
        }
    }
    if let Some(o) = &sess.owner {
        if o.token.mode == token.mode && o.token.digest == token.digest {
            return Disposition::Join { owner: o };
        }
    }
    Disposition::Drive {
        supersedes: sess.owner.as_ref(),
    }
}
