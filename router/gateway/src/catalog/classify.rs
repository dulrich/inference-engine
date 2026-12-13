//! The id classifier: declaration membership and the per-route local classification of a
//! requested id against one catalog snapshot.

use super::Catalog;
use crate::config::Kind;
use crate::relay::Route;
use crate::routing::{self, Candidate, Ingress, Leg, Resolved, Target};
use crate::utility::UtilityKind;
use serde_json::Value;

/// `requested` is `provider/model` with a case-folded provider prefix (the one prefix
/// comparison: catalog and utility declaration, and peer advertisements).
pub fn prefixed(provider: &str, model: &str, requested: &str) -> bool {
    requested
        .trim()
        .split_once('/')
        .is_some_and(|(h, r)| h.trim().eq_ignore_ascii_case(provider) && r.trim() == model)
}

/// `requested` names `model` of `provider`: the bare id or the prefixed form.
pub fn names(provider: &str, model: &str, requested: &str) -> bool {
    model == requested.trim() || prefixed(provider, model, requested)
}

/// Declaration membership: whether this node declares the id, independent of the route. A
/// provider's `models[]` (bare or `provider/model`) or a utility entry declares it; an
/// empty-`models[]` provider declares nothing. Federation keys on this alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Declaration {
    /// Some provider's `models[]` lists it.
    pub catalog: bool,
    /// The utility declaration lists it, with this kind.
    pub utility: Option<UtilityKind>,
}

impl Declaration {
    pub fn declared(self) -> bool {
        self.catalog || self.utility.is_some()
    }
}

/// A local refusal, no upstream call: `{"error":{message,type:"invalid_request_error",code}}`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub status: u16,
    /// The telemetry stage (`route`, `protocol`, `model_resolution`).
    pub stage: &'static str,
    pub code: &'static str,
    pub message: String,
}

impl Refusal {
    fn new(status: u16, stage: &'static str, code: &'static str, message: String) -> Refusal {
        Refusal {
            status,
            stage,
            code,
            message,
        }
    }

    pub fn body(&self) -> Value {
        serde_json::json!({"error": {
            "message": self.message, "type": "invalid_request_error", "code": self.code}})
    }
}

/// The route-specific local result: what this node does with the id on this route if it
/// serves it here. Statuses and bodies are per route, never normalized across routes.
pub enum Local {
    /// Messages and chat: the ordered targets, failed plans included (the envelope).
    Targets(Vec<Target>),
    /// count_tokens: the targets and the first callable candidate, else the 404.
    CountTokens {
        targets: Vec<Target>,
        candidate: Result<Candidate, Refusal>,
    },
    /// Embeddings and rerank: the declared utility entry of the route's kind.
    Utility(Candidate),
    /// `/v1/systemone`: the exact qualified allowlist hit.
    Systemone(Candidate),
    /// Refused here, no upstream call (`wrong_route`, protocol, `model_not_found`).
    Refused(Refusal),
}

/// One id on one route: declaration membership and the local result, two separate facts.
pub struct Classified {
    pub declaration: Declaration,
    pub local: Local,
}

fn shown(requested: &str) -> &str {
    if requested.is_empty() {
        "(none)"
    } else {
        requested
    }
}

fn mismatch(model: &str, provider: &str, ingress: Ingress) -> Refusal {
    let proto = if ingress == Ingress::Chat {
        "OpenAI chat-completions"
    } else {
        "Anthropic Messages"
    };
    let msg = format!("Model \"{model}\" resolves to provider {provider}, which does not speak the {proto} protocol of this route; the gateway never converts protocols.");
    Refusal::new(400, "protocol", "protocol_mismatch", msg)
}

impl Catalog {
    /// Declaration membership of `requested` (today's `served_here`).
    pub fn declaration(&self, requested: &str) -> Declaration {
        Declaration {
            catalog: self
                .providers
                .iter()
                .any(|p| p.models.iter().any(|m| names(&p.name, m, requested))),
            utility: self.utility.lookup(requested).map(|(_, e)| e.kind),
        }
    }

    /// Classify `requested` (the body's `model`, untrimmed) on `route`.
    pub fn classify(&self, route: Route, requested: &str) -> Classified {
        let declaration = self.declaration(requested);
        let local = match route {
            Route::Embeddings | Route::Rerank => self.utility_local(route, requested, declaration),
            Route::Systemone => self.systemone_local(requested),
            _ => self.routed_local(route, requested, declaration),
        };
        Classified { declaration, local }
    }

    fn routed_local(&self, route: Route, requested: &str, d: Declaration) -> Local {
        if let (Some(kind), false) = (d.utility, d.catalog) {
            let msg = format!(
                "Model \"{}\" is a {} model served on {}, not on this route.",
                requested.trim(),
                kind.name(),
                kind.route()
            );
            return Local::Refused(Refusal::new(400, "route", "wrong_route", msg));
        }
        let ingress = route.ingress();
        let mut targets = match routing::resolve(&self.providers, ingress, requested) {
            Resolved::Mismatch { model, provider } => {
                return Local::Refused(mismatch(&model, &provider, ingress))
            }
            Resolved::Targets(t) => t,
        };
        self.name_qualified_form(&mut targets, requested);
        if route != Route::CountTokens {
            return Local::Targets(targets);
        }
        let candidate = targets
            .iter()
            .find_map(|t| t.plan.as_ref().ok())
            .filter(|c| !c.model.is_empty())
            .cloned()
            .ok_or_else(|| {
                let msg = format!(
                    "Model not found for /v1/messages/count_tokens: {}",
                    shown(requested)
                );
                Refusal::new(404, "model_resolution", "model_not_found", msg)
            });
        Local::CountTokens { targets, candidate }
    }

    /// A bare id that only a non-default provider declares: every default target fails
    /// `model_resolution`; the refusal names the `provider/model` form that routes it.
    fn name_qualified_form(&self, targets: &mut [Target], requested: &str) {
        let bare = requested.trim();
        if targets.is_empty() || targets.iter().any(|t| t.explicit || t.plan.is_ok()) {
            return;
        }
        let Some(p) = self
            .providers
            .iter()
            .find(|p| p.models.iter().any(|m| m == bare))
        else {
            return;
        };
        for t in targets.iter_mut() {
            if let Err(a) = &mut t.plan {
                a.message.push_str(&format!(
                    " Model \"{bare}\" is declared by provider {}; request it as \"{}/{bare}\".",
                    p.name, p.name
                ));
            }
        }
    }

    fn utility_local(&self, route: Route, requested: &str, d: Declaration) -> Local {
        let kind = route.utility_kind().unwrap_or(UtilityKind::Embedding);
        let path = route.path();
        let trimmed = requested.trim();
        match self.utility.lookup(requested) {
            Some((p, e)) if e.kind == kind => Local::Utility(Candidate {
                provider: p.clone(),
                model: e.id.clone(),
                leg: Leg::OpenAiChat,
            }),
            Some((_, e)) => {
                let msg = format!(
                    "Model \"{trimmed}\" is a {} model served on {}, not on {path}.",
                    e.kind.name(),
                    e.kind.route()
                );
                Local::Refused(Refusal::new(400, "route", "wrong_route", msg))
            }
            None if d.catalog => {
                let msg = format!(
                    "Model \"{trimmed}\" is not a {} model; {path} serves only declared utility ids.",
                    kind.name()
                );
                Local::Refused(Refusal::new(400, "route", "wrong_route", msg))
            }
            None => {
                let msg = format!("Model not found for {path}: {}", shown(requested));
                Local::Refused(Refusal::new(
                    404,
                    "model_resolution",
                    "model_not_found",
                    msg,
                ))
            }
        }
    }

    /// 0013's strict allowlist: `<provider>/<id>` naming a `systemone` provider (exact name)
    /// and an id in its non-empty `models[]`.
    fn systemone_local(&self, requested: &str) -> Local {
        let hit = requested.trim().split_once('/').and_then(|(name, model)| {
            let p = self
                .providers
                .iter()
                .find(|p| p.name == name && p.kind == Kind::Systemone)?;
            (!p.models.is_empty() && p.models.iter().any(|m| m == model)).then(|| Candidate {
                provider: p.clone(),
                model: model.to_string(),
                // Unused: `Route::Systemone` has its own URL and header case in `upstream`.
                leg: Leg::OpenAiChat,
            })
        });
        match hit {
            Some(c) => Local::Systemone(c),
            None => {
                let msg = format!("Model not found for /v1/systemone: {}", shown(requested));
                Local::Refused(Refusal::new(
                    404,
                    "model_resolution",
                    "model_not_found",
                    msg,
                ))
            }
        }
    }
}
