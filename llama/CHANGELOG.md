# Changelog — llama

All notable changes to the inference-engine `llama` component, released as `llama-vX.Y.Z` tags. Release rule: the `publish` skill's `## Releases` section.

## Unreleased

- New `Qwen4-35B-A3B-UD-IQ2_XXS-coder` entry (alias `qwen4-35b-a3b-iq2xxs-mtp-c256k-kvq4`) and solo matrix set `q4c` (plan `qwen4-coding-recipe-and-replay-trial` WP-1): the Qwen4 35B A3B coding recipe at `-c 262144` with q4_0 K/V, MTP draft 2 and the projector on the CPU. Admitted by the served-container fit gate (258,048 prompt tokens, 537 MiB minimum free). The existing `Qwen4-35B-A3B-UD-IQ2_XXS` entry and `q4_retrieval` set are unchanged.
- `config.yaml` comments trimmed from 1,500 to 716 lines (plan `tn-review-federation-contract-diet` WP-R11). Comment-only: the parsed config is identical. Retired-model and measurement history moved to the model dossiers and `docs/test-matrix-results.md`; the base-URL note now points consumers at the router `:4813`.
- `smoke-inference.sh` (plan `tn-review-federation-contract-diet` WP-R8): a fork cell checks that a fork-served entry is really served by the HIP fork binary and answers the shared probe prompts in `llama/probe-prompts.tsv` with the required words; `--profile <node>` derives its probes from that node's config instead of a node-named code path; `--selftest` runs the offline fixtures. New test slot `LOCAL_FORK`.
- Removed `tools/trio-sessions.sh` (plan `tn-review-federation-contract-diet` WP-R9); the script can be rebuilt from git.
- The CUDA flavour is a `cuda` target of `Dockerfile` (plan `tn-review-federation-contract-diet` WP-R7); `Dockerfile.cuda` is removed and both flavours share one llama-swap build stage. The no-target build is still the Vulkan image. Every final target (`vulkan`, `fork`, `cuda`) bakes the `GIT_SHA` build arg, and `entrypoint.sh`, `entrypoint-cuda.sh` and `hip-llama-server` answer `--build`/`--version` with it inside the image.
- Docs: `AGENTS.md` lists the one `Dockerfile` with its stages, the CUDA and fork files and the current residency sets; `README.md` gains "Nodes / CUDA flavour" and the router front door, and drops the bake-off image and migration history (plan `tn-review-federation-contract-diet` WP-R12).

## 0.4.0 — 2026-12-06

- Retired `gemma-4-12b-qat` from serving (plan `qwen4-serve-retire-gemma` WP-7, user-directed). This is a removal: its model entry, matrix var `gqat` and set `gqat_retrieval` are removed, requests for the alias or its model key now fail, and the name is tombstoned in the consumer registry (reserved forever, never reused). The replacement alias is `qwen4-35b-a3b-iq2xxs-kvq8`; the weights stay in the model store. The HIP fork layer now serves Inkling alone.

## 0.3.0 — 2026-12-06

- Retired six aliases from serving (plan `qwen4-serve-retire-gemma` WP-6, user-directed): `qwen36-a3b`, `qwen38-27b-iq3s`, `qwen38-27b-iq3s-off`, `qwen38-27b-iq3s-low`, `qwen38-27b-iq3s-medium` and `qwen38-27b-iq3s-high`. This is a removal: their model entries, matrix vars and solo sets are removed, requests for those names now fail, and each name is tombstoned in the consumer registry (reserved forever, never reused). The replacement alias is `qwen4-35b-a3b-iq2xxs-kvq8`; the weights stay in the model store. The alias contract text now states the tombstone rule: a retirement is a user-directed removal from serving, recorded as a TOMBSTONE row.
- New alias `qwen4-35b-a3b-iq2xxs-kvq8` (plan `qwen4-serve-retire-gemma` WP-3): Qwen4-35B-A3B UD-IQ2_XXS on Vulkan with the BF16 vision projector on the GPU, `-c 131072`, q8_0 KV, `-fa on`, `--image-min-tokens 1024`, the per-layer token embedding on CPU through mmap, no MTP. It is resident beside `bge-m3`, `bge-reranker-v2` and `bge-small` in the new set `q4_retrieval`, admitted by the headless fit gate on 2026-12-06: deepest request 124,504 prompt tokens with 21 image requests around it, minimum free VRAM 600 MiB against the 512 MiB floor.
- llama.cpp pin moves from b10534 to b13002 (plan `qwen4-serve-retire-gemma`), one Vulkan engine for every llama-swap model; the served tag becomes `crucible-llamacpp-vulkan:b13002-swap243-fork86452073ae80`. Embeddings do not move: against b10534, `bge-m3` agrees to a minimum same-text cosine of 0.9999 and `bge-small` to 1.0000, with identical top-10 results (indicative, one run of 200 samples).

## 0.2.0 — 2026-12-05

- CUDA build flavour (plan `host-c-serving-tier`): `Dockerfile.cuda` builds llama.cpp at tag v1.1.1 against CUDA 12.4.1 for architecture 61 (a Pascal card on a driver that tops out at CUDA 12.4) and carries the same llama-swap `swap` stage as `Dockerfile` (the two move in lockstep); it takes a `GIT_SHA` build argument for the OCI revision label. `entrypoint-cuda.sh` answers `--help`/`--build`/`--version` first and refuses to start unless `llama-server --list-devices` reports a CUDA device (by output body, not exit status).
- `smoke-inference.sh --profile du-host-c` (with `--url`, `--config`, `--only`) smokes a node that serves only the four du-host-c models: embedding dimensions, a rerank order, a chat reply with no think tag, and `/v1/models` `context_length` against the node config's `-c`; every selected probe must run. Without `--profile` the run is unchanged.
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
