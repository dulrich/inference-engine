# Changelog — llama

All notable changes to the inference-engine `llama` component, released as `llama-vX.Y.Z` tags. Release rule: the `publish` skill's `## Releases` section.

## Unreleased

- Retired five aliases from serving (plan `model-store-cleanup`, user-directed): `gemma-4-26b-a4b`, `qwen38-27b-iq3xxs`, `qwen38-27b-q3kxl`, `ling-3-tiny-ud-q6-xl` and `ling-3-tiny-q8`. Their model entries, matrix vars and solo sets are removed and each name is tombstoned in the consumer registry (reserved forever, never reused). The change applies at the next llama restart.
- Fork serving: `gemma-4-12b-qat` (same alias and model key, an engine move) now serves from the HIP fork's `llama-server` through `hip-llama-server` (new `llama_server_hip_chat_common` macro, `-dev ROCm0 -np 1 -fit off`), gaining `-fa on` and `-c 262144`. New alias `inkling-2-mini-q2kxl-kvq8` (Inkling 2 Mini UD-Q2_K_XL, c229376, q8_0 KV, text-only). These entries need the `fork` image target; the default target fails loud on them.
- Residency: the matrix budget is now a headless fit gate (a set's deepest served request, measured live with every member loaded, leaves at least 512 MiB free); older sets keep their desktop-shared footprints.
- Security: the build stage moves to golang 1.27.4 (CVE-2026-97054) for the llama-swap build; llama.cpp and llama-swap versions are unchanged.
- The `--build` / `--version` build id ignores control-plane paths (helper copies, build scripts, vendored packages).

## 0.1.0 — 2026-11-10

- llama.cpp (Vulkan build) plus llama-swap in one container, built from a multi-stage Dockerfile with both upstream versions baked into the image tag.
- llama-swap spawns, swaps and unloads per-model `llama-server` children in-container from a bind-mounted `config.yaml` (models, aliases, ttl, groups), serving embedding, reranking, chat and vision models.
- `entrypoint.sh` refuses to start on a software rasteriser or a glibc-skewed image; the image is dual-use and runs whatever command it is given.
- Ships `smoke-inference.sh`, `deep-health-check.sh` and `tools/hf-gguf-fetch.sh`, a resumable, size-verified GGUF fetcher.
