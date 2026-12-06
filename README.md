# Inference Engine

Local model-serving fleet for sibling-repo consumers. All services are loopback-only (the Inference Console may bind one trusted-LAN interface). Clients reach every model through their node's router on `127.0.0.1:4813`.

- **`inference-engine-llama`** (`llama/`) — llama-swap router over llama.cpp/Vulkan on the GPU (plus the HIP fork for Inkling). Embeddings, reranking, chat, vision. Port **4811**. See `llama/README.md` for the build, the model/alias table, and the smoke test.
- **`inference-engine-onnx`** (`onnx/`) — CPU sidecar serving the `fastino/gliner2-family` entity/classification models and classifier heads that llama.cpp cannot; hot models stay resident, rare ones load lazily and unload when idle. Port **4812**.
- **`inference-router`** (`router/`) — resident mixed local/subscription Anthropic-protocol gateway (the owned Rust gateway, static `inference-router` binary) run as `systemd --user` generations (`inference-router@<activation>.service`): `claude-local/*` → the llama tier, subscription Claude passthrough, OpenRouter legs, the codex providers, `/v1/embeddings` and `/v1/rerank`, and federation with peer routers. Port **4813**.
- **`codex-sidecar`** (`sidecar/`) — Anthropic-Messages front end over `codex app-server`, one child per codex persona; `systemd --user` generations (not a container) behind the router. Port **4877**.
- **`inference-engine-tts`** — GPU TTS tier (Higgs TTS 3 4B render + MOSS-VoiceGenerator design, ROCm). Port **4814**, compose `manual` profile, run only inside its render windows.
- **`inference-console`** — Inference Console (Serving/Router views over `serving-facts-v1`). Port **4810** (dev listener 5810).

Two serving nodes: the primary GPU node runs every service above; a small CUDA node (GTX 1050) runs a CUDA llama tier, the onnx classifier and its own router, federated with the primary's router over WireGuard.

The bake-off harness, queue control plane, and research dashboard (:4816) live in eval-harness `inference_research/` (`eval-harness/inference_research/harness`); the Open WebUI model-row sync lives in `scripts/`.

Consumers: **crucible-datapad** (local chat), **news-ingestion** (embeddings + GLiNER2 extraction), **seven-afterlives** (local chat, conformance-validated optional backend), **obsidian-crucible**'s vault (embed, rerank), Claude Code via the router, and Open WebUI (parked). The alias contract is append-only; the consumer registry lives in `llama/config.yaml`'s header.

Service blocks live in the fleet compose; ports are registered in the fleet's service registry (4810 decade).

Start with the area `README.md` for whichever tier you are touching: `llama/README.md`, `onnx/README.md`, `sidecar/README.md`.
