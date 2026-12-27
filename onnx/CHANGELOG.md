# Changelog — onnx

All notable changes to the inference-engine `onnx` component, released as `onnx-vX.Y.Z` tags. Release rule: the `publish` skill's `## Releases` section.

## 0.1.2 — 2026-12-27

- host-b has a classifier-only registry (`hsc-turn-state`, 2 threads).
- Docs: `AGENTS.md` states that the onnx tier is not federated and has no router route (plan `tn-review-federation-contract-diet` WP-R12).

## 0.1.1 — 2026-12-05

- `smoke-classify.sh` reads the service's own `/health` model types for the classifier-on-extract check: a registry with no extract model skips it with a printed reason, and a `--extract-model` that is not among a registry's extract models fails (classifier-only nodes now pass without a blind skip).
- A per-node registry directory holds node-specific registries (stripped from publication); `models.yaml` stays the registry of record.
- The `--build` / `--version` build id ignores control-plane paths (helper copies, build scripts, vendored packages).

## 0.1.0 — 2026-11-10

- CPU HTTP service serving the GLiNER2-family models through onnxruntime, with no torch and no GPU.
- `POST /v1/extract` for entity extraction and `POST /v1/classify` for zero-shot and sequence classification.
- `models.yaml` is an append-only, bind-mounted alias registry; adding a model is a config append plus a weights fetch, with hot models resident and rare ones lazily loaded with idle unload.
- `entrypoint.sh` asserts torch is absent, a CPU provider resolved and the registry mount is real; ships host-run `smoke-extract.sh` and `smoke-classify.sh` and a torch-parity-gated ONNX exporter in `tools/`.
