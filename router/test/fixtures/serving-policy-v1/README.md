# serving-policy-v1 shared fixtures

The cross-language contract for the `serving-policy-v1` declaration (`router/catalog/AGENTS.md` "Serving policy"; plan `inference-console-serving-views` WP-1). Consumers: the router crate (`router/gateway/tests/policy.rs` loads every file), and WP-3/4/5 (router enforcement, dispatcher, console).

Every file is validated as node `node-a` against `context/` (`gateway.config.json`: peer `node-b`, client `webui`; `catalog.json`: `claude-local` ids `qwen-a` (effortKwargs low+high), `qwen-b` (high only), `plain`, codex ids `gpt-sol` and `gpt-sol-high`; `utility.json`: embedding `emb`).

`valid/` must load: `empty-equivalent.json` (today's behaviour), `schema-only.json`, `labels-retarget.json` (labels with ordered cross-node targets inside one group, `max` delivered through the `high` row, a codex label on an unsuffixed id, a utility label with `effort: null`, a peer target, another node's slice left unchecked), `tombstoned-label.json` (a tombstone keeps its row, no targets), `unknown-section.json` (loads with one `policyWarnings` entry).

`invalid/` must be rejected; `expected-errors.json` maps each file to a substring of its error:

| File | Expected error |
| --- | --- |
| `bad-label-grammar.json` | label id outside `[a-z0-9][a-z0-9.-]*` |
| `label-collides-with-catalog-id.json` | label id equals a catalog id on this node |
| `cross-group-ref.json` | a target outside the label's group |
| `undeliverable-effort.json` | `low` on a row with only `high` |
| `codex-suffix-effort.json` | an effort label on a suffixed codex id |
| `utility-label-with-effort.json` | a utility label with a non-null effort |
| `foreign-principal.json` | this node's `allow` slice names a principal that is not `local` or a `clients[]` name |
| `label-in-openwebui-picker.json` | a label in `picker.openwebui` |
| `member-not-declared.json` | a `models` member on this node that this node does not declare |
| `unknown-field-in-label.json` | an unknown key inside a known section |
| `wrong-schema.json` | a schema other than `serving-policy-v1` |
