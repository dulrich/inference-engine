# Test matrix results — pointer (overnight-test-matrix-redesign, 2026-08-26)

One-pager for the `overnight-test-matrix-redesign` plan WP-6. Records live in `eval-harness/inference_research/harness/records/matrix-v1-dedicated/` (Tier E, capability arm) and `eval-harness/inference_research/harness/records/matrix-v1-dedicated-prod/` (Tier E-prod, production arm + reasoning variants); every cell is schema-v2 and ingested into the bench dashboard (`:4810`, `/api/experiments`, aliases `mxd-*` / `mxdp-*`). Queue definitions and tier rationale: `eval-harness/inference_research/harness/README.md` "Test matrix". All cells: `c 131072`, `battery [timing, needle]`, 3 trials, headless profile (desktop quiesced, VRAM baseline 0.38–0.41 GiB).

## Per-cell verdicts (11 landed cells)

Needle counts are over 27 probes (single + multi needle, positions 0.10/0.45/0.85). `trunc` = `truncated(benign)`: the response cap (256 tokens; 768 for `multi_needle`) was exhausted — for thinking models this is thinking tokens, not a wrong answer. Decode/prefill are medians of the 3 timing rounds / all probes, `server_*` counters.

| Cell | Arm / reasoning | Wall | VRAM loaded | Decode | Prefill | correct / trunc / wrong / degenerate | Outcome |
| --- | --- | --- | --- | --- | --- | --- | --- |
| gemma-4-12b-qat f16 + MTP | greedy | 59 m | 11.1 GiB | 117 t/s | 903 t/s | 19 / 6 / 0 / **2** | failed (degenerate) |
| gemma-4-12b-qat f16 + MTP | production (1.0/0.95/64) | 60 m | 11.1 GiB | 111 t/s | 898 t/s | 8 / 16 / 0 / **3** | failed (degenerate) |
| qwen36-a3b f16 + MTP | greedy, thinking | 83 m | 12.0 GiB | 54 t/s | 617 t/s | 10 / 17 / 0 / 0 | completed |
| qwen36-a3b f16 + MTP | production, thinking | 85 m | 12.0 GiB | 53 t/s | 616 t/s | 10 / 17 / 0 / 0 | completed |
| qwen36-a3b f16 + MTP | production, `--reasoning off` | 82 m | 12.0 GiB | 37 t/s | 618 t/s | **27 / 0 / 0 / 0** | completed |
| qwen38-27b-iq3s q4_0 KV, fa | greedy, thinking | 135 m | 13.9 GiB | 36 t/s | 377 t/s | 26 / 1 / 0 / 0 | completed |
| qwen38-27b-iq3s q4_0 KV, fa | production, thinking | 132 m | 13.9 GiB | 36 t/s | 381 t/s | 23 / 3 / **1** / 0 | completed |
| nemotron-4b-ud f16 | greedy (no production entry) | 23 m | 5.6 GiB | 126 t/s | 2376 t/s | 25 / 0 / **2** / 0 | failed (needle_failure) |
| ling-3-tiny UD-Q4_K_XL f16 | production (1.0/0.95/20) | 31 m | 6.3 GiB | 131 t/s | 1714 t/s | 25 / 2 / 0 / 0 | completed |
| ling-3-tiny UD-Q6_K_XL f16 | production | 32 m | 8.1 GiB | 132 t/s | 1693 t/s | 25 / 2 / 0 / 0 | completed |
| ling-3-tiny Q8_0 f16 | production | 31 m | 9.1 GiB | 129 t/s | 1723 t/s | 24 / 3 / 0 / 0 | completed |

## Notable verdicts

- **Ceilings re-validated machine-readably.** Every served `-c 131072` config loaded and answered 98–128k-token prompts on the dedicated GPU; peak loaded VRAM (qwen38-iq3s 13.9 GiB) leaves ~1.5 GiB on the 15.6 GiB card. No hang, OOM, or watchdog event across 7 windows / ~14 GPU-hours.
- **Gemma degenerates at ~120k under both arms.** Repetition loops at the 0.85 multi-needle position (2 greedy, 3 production), always inside the thinking channel. Production sampling is *worse* for gemma here: T 1.0 lets thinking run the entire cap on 16/27 probes (`content_channel_never_reached`), vs 6/27 greedy.
  - *Annotation 2026-12-01:* these haystacks were coherent Gutenberg text (`haystack_structure: coherent`), not the random-word filler, so the filler confound does not apply here. A different confound does. 9 of the 10 Gemma `degenerate` samples in matrix-v1 (dedicated, dedicated-prod and shared) are `budget_exhausted_in_reasoning` + `content_channel_never_reached` at 63–705 tokens, under the 256/768 cap. That is the thinking-cap artifact described in the gemma4-26b ladder "Quality" note below, not a measured loop. The one sample that reached content (dedicated greedy, multi-needle @0.85, `distinct_2_ratio` 0.36) is the only candidate for a real loop. Measured at 4096 tokens, the 2026-12-01 haystack-attribution spike found that filler amplifies Gemma 4 12B degeneration at 120k (4/9 non-answers vs 1/9 on coherent text, n=3 per cell, indicative), but coherent text still produced one genuine phrase loop at 120k@0.85.
- **The response cap, not recall, is what fails the thinking runs.** qwen36 with thinking: 17/27 truncations, every answered probe correct, identical under greedy and production. `--reasoning off` → 27/27 with no truncation. A *higher* thinking budget cannot be tested until the cap is a queue-level key (`max_tokens` counts thinking tokens; cap is fixed per `batch run`) — follow-up plan candidate.
- **MTP throughput depends on thinking.** qwen36 decode drops 53 → 37 t/s with reasoning off (same VRAM, same prefill) — draft acceptance appears higher on reasoning text than on terse answers. Worth a `spec_decode: base` counterpart (Tier B in the shared queue) before drawing conclusions.
- **q4_0 KV on qwen38-iq3s is clean under greedy** (26/27, 1 cap-truncation); production sampling produced the first wrong answer (single needle @0.45, n=1 — sampling noise not excluded).
- **nemotron multi-needle 7/9** (misses @0.10 and @0.85) under greedy; it has no production sampling entry (card-silent `top_k`), so `sampling_arm: production` would silently re-run the greedy cell — deliberately not queued.
- **Ling ×3 at 131072 in production sampling: 24–25/27 correct, zero wrong**, 129–132 t/s decode and ~1.7k t/s prefill regardless of quant; the 2–3 truncations per quant are cap hits on multi-needle. Quant choice costs 6.3 → 9.1 GiB for no measurable recall or speed difference at this context.
- **Verifier calibration (not data issues), carried from Tier E:** `prompt_tokens_tolerance` fails every cell (prompts 98–128k vs the 111,411 target, ±10% band too tight for the haystack builder) and `vram_arithmetic` fails both qwen36 cells (estimator assumes full 22.8 GB weights resident; `-ncmoe 32` measured 12.0 GiB). Both are follow-up candidates.

## Operator notes learned

- Cell records are written only at cell end; the only live signal is the scratch container's `/slots` at its bridge IP (`docker inspect bakeoff-scratch`), never host `:8899`.
- The dashboard `cancel` route is pre-claim only; to free the GPU mid-cell send SIGTERM to the `batch.py run` process (graceful: cell → `failed/battery_error`, container torn down, queue `paused-resumable`; reset the cell to `pending` in the state file to re-run it). `stop` is pause-after-current-cell and is the right tool when the current cell may finish.
- `pgrep -f '^python3 .*batch.py run'` — an unanchored pattern matches the probing shell itself.
- A lingering router model (e.g. `bge-m3` after an Obsidian session, ttl 1800 s) holds ~1 GiB; `GET :4811/unload` before a headless window.

## Not run / resumable (deferred at closeout, user decision 2026-08-26)

- `matrix-v1-dedicated-prod`: 7 pending cells — four timing-only qwen36 cells (mtp|base × thinking|no-think, ~5–8 min each; answers the "serve no-think without MTP?" question raised by the 53 → 37 t/s observation above), then `qwen38-iq3s-prod-nothink` (interrupted, reset), `qwen36-prod-rb128`, `qwen38-iq3s-prod-rb128` (`--reasoning-budget 128`). Resume: `POST` to the dashboard's control-start endpoint on `:4810` with `{"queueStem":"matrix-v1-dedicated-prod","minutes":360}` on a quiesced desktop (~5.5 h).
- `matrix-v1-shared` (18 cells, Tiers A→B→F→C→D, desktop-shared profile) — **completed**, across six shared windows (`761d080`, `1f7aa0a`, `0a8cb0d`, `232c3ec`, `89e4205`, `2d3e614`; 2026-09-06–2026-09-08), 18/18 terminal (9 completed, 9 failed with model-outcome reasons, no `aborted-hang`). The base-vs-MTP (Tier B) and quantized-KV (Tier C) comparisons it was built for: see "matrix-v1-shared window 1" and "matrix-v1-shared windows 2–6" below.

- `minicpm5-2b-ladder-v1` (9 cells, MiniCPM5-2B F16/Q8_0/Q4_K_M × 32k/64k/128k, headless profile) — **completed** in one window (req `req-20260908T072610Z-77411c53d52546fe`, 2026-09-08 07:27–10:57Z), 9/9 `completed`, 0 wrong / 0 degenerate across 243 probes. See "minicpm5-2b-ladder-v1" below.

## matrix-v1-shared window 1 (`761d080`, req `req-20260906T004242Z-ec6a979eb8684d07`, desktop-shared, 00:43–07:19Z)

Window 1 of the `measurement-backlog-recalibration` plan WP-1 against `matrix-v1-shared` (18 cells, Tiers A→B→F→C→D). All 7 terminal cells below ran under the **greedy (capability) arm** — `temperature 0.0 / top_p 1.0 / top_k 1` — not the production-sampling arm reported at lines 19–21 above. The window went `paused-resumable` after cell 7 against a 270-min deadline (total elapsed 00:43–07:19Z = 6h36m). Records: `eval-harness/inference_research/harness/records/matrix-v1-shared/<cell>/`; state: `eval-harness/inference_research/harness/queues/matrix-v1-shared.state.json`.

| Cell | Arm / reasoning | Wall | VRAM loaded | Decode | Prefill | correct / trunc / wrong / degenerate | Outcome |
| --- | --- | --- | --- | --- | --- | --- | --- |
| gemma-4-12b-qat f16 + MTP | greedy | 59 m | 11.7 GiB | 84 t/s | 913 t/s | 19 / 7 / 0 / **1** | failed (degenerate) |
| qwen36-a3b f16 + MTP | greedy, thinking | 86 m | 12.9 GiB | 48 t/s | 607 t/s | 14 / 13 / 0 / 0 | completed |
| nemotron-4b-ud f16 | greedy | 22 m | 6.6 GiB | 98 t/s | 2366 t/s | 25 / 0 / **2** / 0 | failed (needle_failure) |
| ling-3-tiny UD-Q4_K_XL f16 | greedy | 30 m | 7.3 GiB | 135 t/s | 1731 t/s | 26 / 1 / 0 / 0 | completed |
| ling-3-tiny UD-Q6_K_XL f16 | greedy | 33 m | 9.1 GiB | 128 t/s | 1681 t/s | 26 / 0 / 0 / **1** | failed (degenerate) |
| ling-3-tiny Q8_0 f16 | greedy | 31 m | 10.1 GiB | 128 t/s | 1743 t/s | 25 / 1 / **1** / 0 | failed (needle_failure) |
| qwen38-xxs q4_0 KV, fa | greedy | 134 m | 13.8 GiB | 27 t/s | 380 t/s | **27 / 0 / 0 / 0** | completed |

Cell ids (in table order): `mx-gemma-qat-c128k-f16-mtp-ctkf16-ctvf16-faauto-c131072-1cd55be3`, `mx-qwen36-c128k-f16-mtp-ctkf16-ctvf16-faauto-c131072-8d32c2d0`, `mx-nemotron-c128k-f16-ctkf16-ctvf16-faauto-c131072-74439058`, `mx-ling-ud-q4-c128k-f16-ctkf16-ctvf16-faauto-c131072-de5d379e`, `mx-ling-ud-q6-c128k-f16-ctkf16-ctvf16-faauto-c131072-7a1d7924`, `mx-ling-q8-c128k-f16-ctkf16-ctvf16-faauto-c131072-2291772d`, `mx-qwen38-xxs-c128k-q4q4-fa-ctkq4_0-ctvq4_0-faon-c131072-c2573bb7`.

Set against the production-sampling ling rows at lines 19–21: **ling UD-Q6 under greedy hits the reasoning cap** — `degenerate`, `finish_reason: length`, 768/768 completion tokens — at multi-needle 0.45, where the production-sampling cell on the same quant was clean (25/2/0/0 there vs 26/0/0/1 here). **Ling Q8 under greedy has 1 wrong** (multi-needle 0.45, `finish_reason: stop`), where the production-sampling cell was 24/3/0/0. **qwen38-xxs q4q4 is a new cell with no prior production-arm counterpart and went 27/27** at a median ~380 t/s prefill, but alone ran ~2h14m wall, which is what carried the window's total elapsed past the 270-min deadline and forced the pause after this cell.

11/18 `matrix-v1-shared` cells remain pending (Tiers F/C/D — the quantized-KV comparisons and the remaining gemma/nemotron/qwen36/ling sweep cells) awaiting further shared windows.

**Verifier caveats:** exit 1, solely from the carried `prompt_tokens_tolerance` calibration check, which fails on **all 7 recorded cells** (prompts measured 98k–130k vs the fixed 111,411 target — the haystack builder's tolerance band is still too tight, a known Tier E carryover). `vram_arithmetic`, `schema_conformant`, `records_present` and `wilson_min_trials` pass on all 7. Report totals: 98 checks, 40 pass / 7 fail / 33 unknown (the 11 pending cells have no records) / 18 informational. Source: `eval-harness/inference_research/harness/records/matrix-v1-shared/verify_report.md`.

## matrix-v1-dedicated-prod resume (`77e9f86`, req `req-20260906T073557Z-93de0186a0b1391f`, headless, 07:36–13:15Z)

WP-2 resumed the 7 cells left pending at the 2026-08-26 closeout (the "Not run / resumable" bullet above); the queue is now `completed` (14/14 terminal). The four timing-only cells run 3 timing rounds each on a fixed short prompt (28–30 tokens) — no needle probes, so they carry no correct/trunc/wrong/degenerate counts; Decode is reported per round (cold, hot, hot). Records: `eval-harness/inference_research/harness/records/matrix-v1-dedicated-prod/<cell>/`; state: `eval-harness/inference_research/harness/queues/matrix-v1-dedicated-prod.state.json`.

| Cell | Arm / reasoning | Wall | VRAM loaded | Decode | Prefill | correct / trunc / wrong / degenerate | Outcome |
| --- | --- | --- | --- | --- | --- | --- | --- |
| qwen36-a3b f16, base (no MTP), no-think — timing only | n/a | ~10 s | 10.0 GiB | 32 / 32 / 32 t/s (cold, hot, hot) | n/a (fixed 30-tok prompt) | n/a (timing only) | completed |
| qwen36-a3b f16, base (no MTP), thinking — timing only | n/a | ~10 s | 10.0 GiB | 32 / 32 / 31 t/s (cold, hot, hot) | n/a (fixed 28-tok prompt) | n/a (timing only) | completed |
| qwen36-a3b f16 + MTP, no-think — timing only | n/a | ~8 s | 12.2 GiB | 44 / 40 / 41 t/s (cold, hot, hot) | n/a (fixed 30-tok prompt) | n/a (timing only) | completed |
| qwen36-a3b f16 + MTP, thinking — timing only | n/a | ~15 s | 12.2 GiB | 48 / 52 / 57 t/s (cold, hot, hot) | n/a (fixed 28-tok prompt) | n/a (timing only) | completed |
| qwen38-27b-iq3s q4_0 KV, fa | production (1.0/0.95/20), no-think | 129 m | 14.1 GiB | 26 t/s | 376 t/s | **27 / 0 / 0 / 0** | completed |
| qwen36-a3b f16 + MTP | production (1.0/0.95/20), reasoning-budget 128 | 78 m | 12.2 GiB | 47 t/s | 649 t/s | 24 / 0 / **3** / 0 | failed (needle_failure) |
| qwen38-27b-iq3s q4_0 KV, fa | production (1.0/0.95/20), reasoning-budget 128 | 131 m | 14.1 GiB | 26 t/s | 380 t/s | 24 / 0 / **3** / 0 | failed (needle_failure) |

Cell ids (in table order): `mxdp-qwen36-c128k-f16-timing-base-nothink-ctkf16-ctvf16-faauto-c131072-60601124`, `mxdp-qwen36-c128k-f16-timing-base-think-ctkf16-ctvf16-faauto-c131072-447e38a2`, `mxdp-qwen36-c128k-f16-timing-mtp-nothink-ctkf16-ctvf16-faauto-c131072-27ef8a46`, `mxdp-qwen36-c128k-f16-timing-mtp-think-ctkf16-ctvf16-faauto-c131072-a609f0c5`, `mxdp-qwen38-iq3s-c128k-q4q4-fa-prod-nothink-ctkq4_0-ctvq4_0-faon-c131072-41f57002`, `mxdp-qwen36-c128k-f16-mtp-prod-rb128-ctkf16-ctvf16-faauto-c131072-feb547bf`, `mxdp-qwen38-iq3s-c128k-q4q4-fa-prod-rb128-ctkq4_0-ctvq4_0-faon-c131072-62da3ac9`.

**"Serve no-think without MTP?" — answered: no, keep MTP.** base-nothink decode holds at 32 t/s across all 3 rounds (same as base-think's 31–32 t/s — thinking on/off doesn't move base's number); mtp-nothink decode is 40–44 t/s, a ~25–35% gain over base that survives with reasoning off, even though it's below mtp-think's 48–57 t/s. MTP's no-think floor (40–44 t/s) still clears base's ceiling either way (31–32 t/s) — the answer to the question raised by the earlier 53→37 t/s thinking-vs-no-think MTP drop is that MTP is still worth serving in the no-think configuration.

`mxdp-qwen36-…-mtp-prod-rb128` misses one `multi_needle` probe at position 0.10 (`finish_reason: stop`) and two `passage_qa` probes exhaust the 256-token response cap at positions 0.10 and 0.85 (`finish_reason: length`, 256/256 completion tokens) — for two of the three, an answer-length interaction with `--reasoning-budget 128`, not a recall miss. `mxdp-qwen38-iq3s-…-prod-rb128` misses three probes, all clustered at position 0.45 (two `multi_needle`, one `passage_qa`, all `finish_reason: stop`, well under the cap) — a position-specific failure, not a length-cap artifact.

**Backstop gate 2026-09-12 (the `local-leg-claude-code-serving-fit` plan WP-2, `--reasoning-budget 8192` on the served `qwen38-27b-iq3s` entry, orchestrator-run).** Baseline (unbudgeted, before the llama restart) vs budgeted, same invocations — `run_harness.py needle --alias qwen38-27b-iq3s --position-fraction 0.45 --max-tokens 1024 --seed 1234` at `--size moderate` and at `--size near_ceiling --context-ceiling 131072`: **all four `correct: true`, `finish_reason: stop`** (logs from a fleet session `/tmp/wp2-needle-{baseline,budgeted}.log`, 2026-09-13 01:0x–01:3xZ). The regression-sensitive position from the `rb128` cell above passes at 8192 on both sizes, so `reasoning: "budgeted"` on that entry is a gated fact, not a projection; the four `qwen38-27b-iq3s-{off,low,medium,high}` effort entries were not needle-gated (explicit client choice — see `docs/model-capabilities.md`).

**Verifier caveats:** exit 1, from carried calibration checks only — `prompt_tokens_tolerance` fails on **all 10 probe cells** in the full 14-cell queue (prompts measured 97k–128k vs the 111,411 target). It is `unknown` on the 4 timing-only cells (no probes by design, so no `target_tokens`/`prompt_tokens` pair exists to check). `vram_arithmetic` fails on the **2 qwen36 MTP production cells** (`mtp-prod` and `mtp-prod-nothink`; the estimator assumes the full ~22.85 GB weight file resident, giving `ratio` ≈ 0.37 against the [0.4x, 3.0x] band, vs `-ncmoe 32`'s measured ~12.5 GiB delta — the same Tier E estimator gap carried forward, not new data). `records_present`, `schema_conformant`, `wilson_min_trials` and `abort_state` pass for all 14 cells. Report totals: 85 checks, 55 pass / 12 fail / 4 unknown / 14 informational. Source: `eval-harness/inference_research/harness/records/matrix-v1-dedicated-prod/verify_report.md`.

The RAM A/B/C spike (the `qwen4exp-ram-ab-spike` plan) remains parked at WP-2, pending a user-named quiet active period with no other agents running against the fleet.

## matrix-v1-shared windows 2–6 (`1f7aa0a`→`2d3e614`, desktop-shared, 2026-09-06 20:36Z–2026-09-08 00:58Z)

Five further shared windows completed the remaining 11 `matrix-v1-shared` cells (Tier A tail, Tier B, Tier F, Tier C, Tier D — tier definitions: `eval-harness/inference_research/harness/README.md` "Test matrix"). The queue is now `queue_state: completed`, 18/18 terminal (9 completed, 9 failed with model-outcome reasons — no `aborted-hang`/`crashed`). Window numbering below is authoritative for the `measurement-backlog-recalibration` plan; the `89e4205` commit subject reads "window 2" but per the plan's corrected Status line this is window 5.

- w2 `1f7aa0a`, req `req-20260906T203631Z-c32af1061e667c3b`, 20:36–23:43Z 2026-09-06 — Tier A tail: qwen38-iq3s c128k q4q4, qwen38-q3kxl c64k q4q4 (Tier A complete, 9/9, after this window)
- w3 `0a8cb0d`, req `req-20260907T004759Z-8cc5d6207b494497`, 00:48–01:50Z 2026-09-07 — Tier B: gemma-qat c128k f16 base
- w4 `232c3ec`, req `req-20260907T015207Z-46ac589382487c8a`, 01:52–02:24Z 2026-09-07 — Tier C: nemotron c128k q4q4
- w5 `89e4205`, req `req-20260907T094443Z-e8ccf313f2fe4af1`, 09:45–17:59Z 2026-09-07 (480 min) — Tier B: qwen36 c128k base; Tier F: qwen36 c128k prod, gemma-qat c128k prod; Tier C: gemma-qat c128k q4q4, ling UD-Q4 c128k q4q4; Tier D: nemotron c256k f16
- w6 `2d3e614`, req `req-20260907T215839Z-16fa2c11d8d04c24`, 21:59Z 2026-09-07–00:58Z 2026-09-08 — Tier D: gemma-qat c256k f16 mtp (the queue's last cell; 18/18 terminal)

Records: `eval-harness/inference_research/harness/records/matrix-v1-shared/<cell>/`; state: `eval-harness/inference_research/harness/queues/matrix-v1-shared.state.json`.

**Memory-state flag (mandatory, every row):** w2–w4 ran at RAM state A (2×32 GB JEDEC 4800 MT/s — unchanged from window 1); w5–w6 ran at state B (2×32 GB EXPO 6000 MT/s, trained at `3594263`, the `qwen4exp-ram-ab-spike` plan). Per `docs/qwen4exp-ram-ab-spike.md`, A→B moved host membench bandwidth/gather +16%/+17% and a CPU-offload model's 16k-context decode +7.6–8.0%, but its own GPU-resident control cell moved only +0.9% (inside round-to-round spread). Every cell in this section is fully GPU-resident (`-ngl 99`), so the state change is expected to be negligible for all of them — the column is still carried per row below rather than assumed.

| Cell | Tier | Arm / reasoning | RAM state | Wall | VRAM loaded | Decode | Prefill | correct / trunc / wrong / degenerate | Outcome |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| qwen38-27b-iq3s q4_0 KV, fa | A | greedy | A (JEDEC 4800) | 136 m | 14.2 GiB | 26 t/s | 376 t/s | 25 / 2 / 0 / 0 | completed |
| qwen38-27b-q3kxl q4_0 KV, fa (c64k) | A | greedy | A (JEDEC 4800) | 51 m | 14.0 GiB | 28 t/s | 522 t/s | 26 / 1 / 0 / 0 | completed |
| gemma-4-12b-qat f16, base (no MTP) | B | greedy | A (JEDEC 4800) | 62 m | 11.0 GiB | 51 t/s | 901 t/s | 17 / 9 / 0 / **1** | failed (degenerate) |
| nemotron-4b-ud q4_0 KV, fa | C | greedy | A (JEDEC 4800) | 31 m | 4.5 GiB | 103 t/s | 1659 t/s | 25 / 0 / **2** / 0 | failed (needle_failure) |
| qwen36-a3b f16, base (no MTP) | B | greedy, thinking | B (EXPO 6000) | 82 m | 10.0 GiB | 30 t/s | 659 t/s | 13 / 14 / 0 / 0 | completed |
| qwen36-a3b f16 + MTP | F | production (1.0/0.95/20), thinking | B (EXPO 6000) | 84 m | 12.2 GiB | 50 t/s | 627 t/s | 7 / 20 / 0 / 0 | completed |
| gemma-4-12b-qat f16 + MTP | F | production (1.0/0.95/64) | B (EXPO 6000) | 60 m | 11.2 GiB | 77 t/s | 912 t/s | 13 / 14 / 0 / 0 | completed |
| gemma-4-12b-qat q4_0 KV + MTP, fa | C | greedy | B (EXPO 6000) | 119 m | 8.8 GiB | 64 t/s | 455 t/s | 13 / 12 / 0 / **2** | failed (degenerate) |
| ling-3-tiny UD-Q4_K_XL q4_0 KV, fa | C | greedy | B (EXPO 6000) | 89 m | 5.9 GiB | 108 t/s | 601 t/s | 23 / 4 / 0 / 0 | completed |
| nemotron-4b-ud f16 (c256k) | D | greedy | B (EXPO 6000) | 60 m | 7.9 GiB | 76 t/s | 1698 t/s | 21 / 0 / **6** / 0 | failed (needle_failure) |
| gemma-4-12b-qat f16 + MTP (c256k) | D | greedy | B (EXPO 6000) | 179 m | 13.9 GiB | 59 t/s | 586 t/s | 12 / 13 / **1** / **1** | failed (degenerate) |

Cell ids (in table order): `mx-qwen38-iq3s-c128k-q4q4-fa-ctkq4_0-ctvq4_0-faon-c131072-fee2cb77`, `mx-qwen38-q3kxl-c64k-q4q4-fa-ctkq4_0-ctvq4_0-faon-c65536-cd3baabe`, `mx-gemma-qat-c128k-f16-base-ctkf16-ctvf16-faauto-c131072-9afffa7f`, `mx-nemotron-c128k-q4q4-fa-ctkq4_0-ctvq4_0-faon-c131072-6a866129`, `mx-qwen36-c128k-f16-base-ctkf16-ctvf16-faauto-c131072-41baab12`, `mx-qwen36-c128k-f16-prod-ctkf16-ctvf16-faauto-c131072-5d38307a`, `mx-gemma-qat-c128k-f16-prod-ctkf16-ctvf16-faauto-c131072-bf0431b6`, `mx-gemma-qat-c128k-q4q4-fa-ctkq4_0-ctvq4_0-faon-c131072-df739795`, `mx-ling-ud-q4-c128k-q4q4-fa-ctkq4_0-ctvq4_0-faon-c131072-c18f80b4`, `mx-nemotron-c256k-f16-ctkf16-ctvf16-faauto-c262144-4e6d7906`, `mx-gemma-qat-c256k-f16-mtp-ctkf16-ctvf16-faauto-c262144-1afee66e`.

**TTFT — not recorded.** The needle-probe schema (`samples.jsonl` `longcontext_probe` rows) carries only `server_prompt_eval_tok_s`/`server_eval_tok_s` (the Prefill/Decode columns above, medians over each cell's 27 probes); there is no per-probe time-to-first-token field. The harness's only recorded TTFT (`first_request_e2e_ttft_ms`, on `timing_round` rows) belongs to a different, fixed 28–35-token prompt used for the separate cold/hot timing battery, not the 100k+-token needle prompts these rows report — carrying that number into this table would misrepresent it as a long-context TTFT, so every row's TTFT is "not recorded" rather than invented.

**Tier B — base vs MTP (n=1 cell per arm).** qwen36-a3b f16: base (no MTP, greedy) 30 t/s decode / 659 t/s prefill, 13/27 correct (14 truncated) vs the window-1 MTP arm (greedy) 48 t/s / 617 t/s, 14/27 correct (13 truncated) — MTP is +60% decode at essentially matched prefill and the same correctness band, the expected MTP shape (decode-only speedup). gemma-4-12b-qat f16: base (greedy) 51 t/s / 901 t/s, 17/27 correct (9 truncated, 1 degenerate) vs the window-1 MTP arm (greedy) 84 t/s / 913 t/s, 19/27 correct (7 truncated, 1 degenerate) — MTP +65% decode at matched prefill, correctness in the same band.

**Tier F — production sampling (n=1 cell per arm).** qwen36-a3b f16+MTP: greedy (window 1) 48 t/s / 617 t/s, 14/27 correct vs production (1.0/0.95/20, thinking) 50 t/s / 627 t/s, 7/27 correct (20 truncated) — decode is flat, but correctness roughly halves, the loss going entirely to cap-truncation (the same production-sampling-lengthens-answers shape already noted for the Tier E-prod table above). gemma-4-12b-qat f16+MTP: greedy (window 1) 84 t/s / 913 t/s, 19/27 correct vs production (1.0/0.95/64) 77 t/s / 912 t/s, 13/27 correct (14 truncated) — decode −8%, correctness down by the same truncation mechanism.

**Tier C — quantized KV (n=1 cell per arm).** nemotron-4b-ud c128k: f16 (window 1) 98 t/s / 2366 t/s, 25/27 correct (2 wrong) vs q4_0 KV+fa 103 t/s / 1659 t/s, 25/27 correct (2 wrong) — decode flat-to-slightly-up, prefill −30%, no correctness change. ling-3-tiny UD-Q4_K_XL c128k: f16 (window 1) 135 t/s / 1731 t/s, 26/27 correct (1 truncated) vs q4_0 KV+fa 108 t/s / 601 t/s, 23/27 correct (4 truncated) — decode −20%, prefill −65%, a small correctness drop. gemma-4-12b-qat f16+MTP c128k: greedy f16 (window 1) 84 t/s / 913 t/s, 19/27 correct vs q4_0 KV+fa (greedy) 64 t/s / 455 t/s, 13/27 correct (12 truncated, 2 degenerate) — decode −24%, prefill −50%, correctness down. The q4q4 cells also flip `-fa` from `auto` to `on` (mechanically required for quantized KV in llama.cpp), a confound this single-cell comparison cannot separate from the KV-quant effect itself.

**Tier D — 128k vs 256k (n=1 cell per arm).** nemotron-4b-ud f16: c128k (window 1) 98 t/s / 2366 t/s, 25/27 correct (2 wrong) vs c256k 76 t/s / 1698 t/s, 21/27 correct (6 wrong) — decode −22%, prefill −28%, and correctness drops meaningfully at the longer context. Both cells are fully GPU-resident, so the A→B RAM-state change between them (see the flag above) is not expected to explain this move.

**Verifier caveats:** exit 1, from carried calibration checks only. `prompt_tokens_tolerance` fails on **16 of the 18** now-recorded cells (only `mx-nemotron-c256k-f16-…` and `mx-gemma-qat-c256k-f16-mtp-…` pass — both are the two c256k Tier D cells, whose larger fixed haystack budget apparently lands inside the ±10% band that the 128k cells consistently overshoot). `vram_arithmetic`, `schema_conformant`, `records_present` and `wilson_min_trials` pass on all 18 cells. Report totals (full 18-cell queue): 109 checks, 75 pass / 16 fail / 0 unknown / 18 informational. Source: `eval-harness/inference_research/harness/records/matrix-v1-shared/verify_report.md`.

## minicpm5-2b-ladder-v1 (req `req-20260908T072610Z-77411c53d52546fe`, headless, 2026-09-08 07:27–10:57Z)

WP-3 of the `minicpm5-2b-context-ladder` plan: the 9-cell power-of-two context ladder for `openbmb/MiniCPM5-2B-GGUF` (F16 5.04 GB / Q8_0 2.68 GB / Q4_K_M 1.56 GB × 32k/64k/128k, f16 KV, `-fa auto`, greedy capability arm, no MTP, `--jinja` with thinking disabled by the harness's minicpm family profile). One 420-min window on `bakeoff-scratch` (`b10534-swap243`) under the `headless` profile — quiesced baseline 0.58 GiB (router models unloaded, desktop idle), well under the 1.5 GiB refusal ceiling; every cell admitted, including F16 c128k (the fit-lock's pinned-headless `excluded` classification of that cell is a test-artifact of the 12.8 GiB/1 GiB injection, not a live outcome — it loaded at 10.25 GiB against a live budget of ≈14.8 GiB). Queue `queue_state: completed`, 9/9 `completed`, no `aborted-hang`/`crashed`, 3 h 30 m wall for the whole ladder. Records: `eval-harness/inference_research/harness/records/minicpm5-2b-ladder-v1/<cell>/`; state: `eval-harness/inference_research/harness/queues/minicpm5-2b-ladder-v1.state.json`; load probe (Q4_K_M, by body): `records/minicpm5-2b-ladder-v1/probe-minicpm5-2b/`.

**Memory-state flag (mandatory, every row):** all 9 cells ran at RAM state B (2×32 GB EXPO 6000 MT/s, unchanged since `3594263`). Every cell is fully GPU-resident (`-ngl 99`), so host RAM state is expected to be negligible for all of them.

| Cell | Quant | Context | Arm | RAM state | Wall | VRAM loaded | Decode (probes) | Decode (timing, cold/hot/hot) | Prefill | correct / trunc / wrong / degenerate | Outcome |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| mc2-q4km-c32k-f16 | Q4_K_M | 32k | greedy | B (EXPO 6000) | 5 m | 3.3 GiB | 139 t/s | 169 / 175 / 190 t/s | 3191 t/s | 26 / 1 / 0 / 0 | completed |
| mc2-q8-c32k-f16 | Q8_0 | 32k | greedy | B (EXPO 6000) | 5 m | 4.3 GiB | 122 t/s | 148 / 156 / 169 t/s | 3292 t/s | **27 / 0 / 0 / 0** | completed |
| mc2-f16-c32k-f16 | F16 | 32k | greedy | B (EXPO 6000) | 5 m | 6.2 GiB | 88 t/s | 102 / 109 / 110 t/s | 3359 t/s | **27 / 0 / 0 / 0** | completed |
| mc2-q4km-c64k-f16 | Q4_K_M | 64k | greedy | B (EXPO 6000) | 15 m | 4.7 GiB | 108 t/s | 170 / 175 / 196 t/s | 1972 t/s | 24 / 3 / 0 / 0 | completed |
| mc2-q8-c64k-f16 | Q8_0 | 64k | greedy | B (EXPO 6000) | 14 m | 5.6 GiB | 97 t/s | 148 / 155 / 169 t/s | 1982 t/s | 25 / 2 / 0 / 0 | completed |
| mc2-f16-c64k-f16 | F16 | 64k | greedy | B (EXPO 6000) | 15 m | 7.6 GiB | 75 t/s | 104 / 111 / 112 t/s | 2024 t/s | 25 / 2 / 0 / 0 | completed |
| mc2-q4km-c128k-f16 | Q4_K_M | 128k | greedy | B (EXPO 6000) | 51 m | 7.4 GiB | 74 t/s | 171 / 176 / 197 t/s | 1077 t/s | 23 / 4 / 0 / 0 | completed |
| mc2-q8-c128k-f16 | Q8_0 | 128k | greedy | B (EXPO 6000) | 50 m | 8.3 GiB | 69 t/s | 149 / 156 / 170 t/s | 1106 t/s | 24 / 3 / 0 / 0 | completed |
| mc2-f16-c128k-f16 | F16 | 128k | greedy | B (EXPO 6000) | 50 m | 10.3 GiB | 57 t/s | 104 / 110 / 112 t/s | 1119 t/s | 25 / 2 / 0 / 0 | completed |

Cell ids (in table order): `mc2-q4km-c32k-f16-ctkf16-ctvf16-faauto-c32768-760418a9`, `mc2-q8-c32k-f16-ctkf16-ctvf16-faauto-c32768-868011c9`, `mc2-f16-c32k-f16-ctkf16-ctvf16-faauto-c32768-d8be8e51`, `mc2-q4km-c64k-f16-ctkf16-ctvf16-faauto-c65536-0c17f00c`, `mc2-q8-c64k-f16-ctkf16-ctvf16-faauto-c65536-846daf65`, `mc2-f16-c64k-f16-ctkf16-ctvf16-faauto-c65536-452b1a3e`, `mc2-q4km-c128k-f16-ctkf16-ctvf16-faauto-c131072-939ca587`, `mc2-q8-c128k-f16-ctkf16-ctvf16-faauto-c131072-92526252`, `mc2-f16-c128k-f16-ctkf16-ctvf16-faauto-c131072-b1b3c95c`.

Two decode columns because they measure different things: "Decode (probes)" is the median `server_eval_tok_s` over the cell's 27 needle probes — decode *with a full 30k–125k-token KV attached*, which is what the ladder is for; "Decode (timing)" is the three fixed-short-prompt timing rounds (28–30-token prompt, 64-token cap), the harness's usual context-free number and the one comparable to the roofline-spike rows. **TTFT — not recorded** (same schema reason as the matrix-v1-shared sections above: no per-probe TTFT field on `longcontext_probe` rows; the timing rounds' `first_request_e2e_ttft_ms` belongs to the 28–30-token prompt, not a long-context prefill).

**Quality — the ladder is flat.** 0 wrong and 0 degenerate on all 243 probes; every non-correct verdict is `truncated(benign)` (cap hit while still answering, `finish_reason: length`), and those concentrate in `passage_qa` at 64k/128k (all 9 trunc verdicts on the 128k rows are `passage_qa`; 4 of the 7 at 64k; the 32k rows have at most 1). Correctness does not separate the three quants at any context (32k: 26–27; 64k: 24–25; 128k: 23–25/27), and the 128k rows are the cleanest 128k cells this harness has recorded on a ≤4B dense model (nemotron-4b-ud f16 c128k: 25/0/**2**/0; ling-3-tiny Q8: 25/1/**1**/0 — matrix-v1-shared window 1).

**Speed — quant buys decode, context costs it, prefill is quant-independent.** Context-free decode (timing rounds, hot): Q4_K_M ≈ 175–197 t/s, Q8_0 ≈ 156–170, F16 ≈ 110–112 — the 1.56 / 2.68 / 5.04 GB weight sizes in bandwidth-bound proportion. With the KV attached, every quant loses decode the same way: Q4_K_M 139 → 108 → 74 t/s, Q8_0 122 → 97 → 69, F16 88 → 75 → 57 across 32k → 64k → 128k — i.e. at 128k the Q4_K_M/F16 decode gap shrinks from 1.6× (32k) to 1.3×, because attention over the ~120k-token f16 KV is the same cost for all three. Prefill is flat across quants within ~5% at every rung (3.2–3.4k t/s at 32k, ~2.0k at 64k, ~1.1k at 128k) — compute-bound, halving per context doubling as expected from attention growth. VRAM loaded (KV ≈ 43 KB/token f16): 3.3/4.3/6.2 GiB at 32k, 4.7/5.6/7.6 at 64k, 7.4/8.3/10.3 at 128k; the F16 c128k cell's 10.25 GiB leaves ≈4.5 GiB of the live headless budget, and every cell would also fit the static 12.8 GiB desktop-shared cap (dry-run margin ≥ 2.36 GiB).

**Serving read.** For the ladder's purpose (which quant/context to register as `minicpm5-2b-*` production aliases — deferred, aliases stay reserved-only per the README), Q8_0 is the no-regret pick: correctness indistinguishable from F16 at every rung, decode 30–40% above F16 context-free and ~20% above at 128k, and c128k at 8.3 GiB coexists with a ~4 GiB retrieval group. Q4_K_M's extra decode is real (≈+12% over Q8_0 at 128k, +14% at 32k) at the same correctness, so it is a legitimate choice if VRAM headroom matters more than the small quality-risk margin these 27-probe cells cannot resolve (n=1 per cell; Wilson bounds not claimed).

**Verifier caveats:** exit 1, solely from the carried `prompt_tokens_tolerance` calibration check — and here it fails on **all 9 cells**, not only the 128k ones: MiniCPM5's tokenizer lands the fixed haystack 6–15% over the target at every rung (32k: 30.6–31.1k vs 27,852; 64k: 61.3–63.0k vs 55,705; 128k: 122.6–128.0k vs 111,411), so the ±10% band is exceeded across the board, not just the 128k overshoot seen on other families. The prompts still sit safely under each cell's `-c` (max 127,961 vs 131,072 at 128k), so no probe was context-truncated. `records_present`, `schema_conformant`, `vram_arithmetic` (ratios 0.94–1.01) and `wilson_min_trials` pass on all 9; `abort_state` pass. Report totals: 55 checks, 37 pass / 9 fail / 0 unknown / 9 informational. Source: `eval-harness/inference_research/harness/records/minicpm5-2b-ladder-v1/verify_report.md`.

## lm-ab-v1 (req `req-20260908T182410Z-a5717fca30c169cb`, headless, 2026-09-08 18:25–18:27Z)

WP-3 of the `moe-offload-load-mode-and-qwen4exp-fit-math` plan: the 4-cell `--load-mode` A/B that records, through the harness, the scratch measurement behind WP-1's production change (`9b8a242`: `qwen36-a3b` gains `--load-mode none`). Two pairs at each entry's production context and KV type — the MoE-offload recipe (`qwen36-a3b-mtp`: Qwen3.6-35B-A3B UD-Q4_K_XL, `-ncmoe 32`, `--spec-type draft-mtp`, `-ub 2048`, f16 KV, `-fa auto`, `c 131072`) and a dense all-GPU control (`qwen38-iq3s`: Qwen3.8-27B UD-IQ3_S, `-ngl 99` only, q4_0/q4_0 KV, `-fa on`, `c 131072`) — each run once with `-lm` absent (mmap, the default) and once with `-lm none`, `battery ["vram","timing"]`, greedy, `timing_prompt_tokens 8000` / 256-token cap / 3 rounds. One 90-minute window requested via the control plane on `bakeoff-scratch` (`b10534-swap243`) under `headless` — preflight per the plan's audit B3: `GET /unload` first (WP-1's gate had left `qwen36-a3b` + the retrieval pair router-resident), `/running` confirmed `[]`, quiesced baseline 0.57 GiB (Obsidian closed), under the 1.5 GiB refusal ceiling; every cell admitted, including the dense pair the fit-lock pins `excluded` (the same 12.8 GiB/1 GiB test-injection artifact as the `mxd-qwen38-iq3s-c128k` precedent — live they loaded at 14.05 GiB against a ≈15.9 GB live budget). Queue `queue_state: completed`, 4/4 `completed`, no `aborted-hang`/`crashed`, **2 m 31 s wall for all four cells** (router outage ≈3 min against the plan's ≈75 min allowance). Records: `eval-harness/inference_research/harness/records/lm-ab-v1/<cell>/`; state: `eval-harness/inference_research/harness/queues/lm-ab-v1.state.json`.

**Memory-state flag (mandatory, every row):** all 4 cells ran at RAM state B (2×32 GB EXPO 6000 MT/s, unchanged since `3594263`). The dense pair is fully GPU-resident, so host RAM state is negligible for it; the MoE pair has 32 layers of routed experts CPU-resident (`-ncmoe 32`), so its numbers are RAM-state-B numbers specifically — and `-lm none` is precisely a change in *how* those CPU-resident tensors are held (anonymous pinned `Vulkan_Host` buffer vs page-cache-backed `CPU_Mapped`).

| Cell | Model | `-lm` | RAM state | Wall | VRAM loaded | Prompt tokens | Prefill (cold) | TTFT (cold) | Decode (cold / hot / hot) | Outcome |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| lmab-qwen38-mmap-c128k | Qwen3.8-27B IQ3_S (dense) | mmap | B (EXPO 6000) | 38 s | 14.05 GiB | 5320 | 763.5 t/s | 6978 ms | 34.1 / 33.9 / 34.1 t/s | completed |
| lmab-qwen38-none-c128k | Qwen3.8-27B IQ3_S (dense) | none | B (EXPO 6000) | 33 s | 14.05 GiB | 5320 | 763.1 t/s | 6981 ms | 34.3 / 34.2 / 33.9 t/s | completed |
| lmab-qwen36-mmap-c128k | Qwen3.6-35B-A3B Q4_K_XL (`-ncmoe 32`, MTP) | mmap | B (EXPO 6000) | 40 s | 12.19 GiB | 5278 | 782.4 t/s | 6756 ms | 37.7 / 40.9 / 43.8 t/s | completed |
| lmab-qwen36-none-c128k | Qwen3.6-35B-A3B Q4_K_XL (`-ncmoe 32`, MTP) | none | B (EXPO 6000) | 37 s | 12.21 GiB | 5278 | **1889.2 t/s** | **2805 ms** | **58.5 / 44.0 / 57.2 t/s** | completed |

Cell ids (in table order): `lmab-qwen38-mmap-c128k-ctkq4_0-ctvq4_0-faon-c131072-f9631d23`, `lmab-qwen38-none-c128k-ctkq4_0-ctvq4_0-faon-c131072-1f202b21`, `lmab-qwen36-mmap-c128k-ctkf16-ctvf16-faauto-c131072-f18b0d5f`, `lmab-qwen36-none-c128k-ctkf16-ctvf16-faauto-c131072-bb080a73`.

**Reading the columns.** "Prefill (cold)" is `server_prompt_eval_tok_s` on round 0, the only round that actually prefills — rounds 1–2 are hot (`cached_tokens` 5316/5278 of 5320/5278, `cache_assertion_passed: true`), so their prompt-eval covers ≤4 tokens and is not a prefill measurement; the A/B on prefill is therefore n=1 per cell, which is why the cold TTFT (`first_request_e2e_ttft_ms`, the same prefill measured end-to-end) is carried as an independent second witness. "Prompt tokens" is the harness's 8000-target resolved through each tokenizer (`chars_per_token 4.0` under-estimates both), identical within each pair, so the pairs are like-for-like. `model_load_seconds` is not recorded on `timing_round` rows (the vram battery records loaded bytes, not load time).

**Pre-registered expectations vs outcome.** (1) MoE pair prefill ratio none/mmap ≥ 1.5× — **2.415×** (782 → 1889 t/s; cold TTFT 6756 → 2805 ms, ratio 2.41 — the two witnesses agree). Larger than the scratch `+80%` in the plan's Context table (877/959 → 1590/1738 t/s at 2013 tokens), consistent with the prefill win growing with prompt depth as the expert-dense phase dominates. **Met.** (2) MoE pair decode within ±3% — **not met, in the favourable direction**: `none` decodes +19.5% on the hot mean (42.3 → 50.6 t/s; per-round 37.7/40.9/43.8 vs 58.5/44.0/57.2) and +55% cold. The scratch measurement saw decode flat (45.5 → 44.5 t/s) at a ~150-token decode after a 2k prompt; here the 256-token decode follows a 5.3k prompt with MTP speculation on, and the `none` arm's round-to-round spread (44–58 t/s) is wider than mmap's (38–44) — MTP acceptance varies by round on a greedy continuation prompt, so n=3 cannot separate "faster expert reads from pinned memory" from "acceptance-rate luck". Recorded as a finding: the production change's justification stays the prefill win, which is robust; decode is *at least not worse* under `none` on every round of this window. (3) Dense pair within ±5% on both — prefill 1.000× (763.5 vs 763.1), decode 1.002× hot / 1.007× cold. **Met** — `-lm none` is inert for an all-GPU entry, confirming the recipe is MoE-offload-specific and not a fleet rollout (Decisions locked 1).

**VRAM.** Dense pair 14.05 GiB loaded either way (the fit-lock's whole-file + KV estimate of 21.9 GB over-predicts by 1.5× — IQ3_S weights map at 12.04 GB but the q4_0 KV at 128k lands well under the 9.8 GB estimate); MoE pair 12.19 / 12.21 GiB — `-lm none` moves nothing between GPU and host (+16 MiB, inside the baseline jitter), as expected for a load-*path* flag rather than a placement flag. Verifier `vram_arithmetic` ratios 1.34 (MoE) / 0.66 (dense), both inside the [0.4, 3.0] band.

**Verifier:** exit 0 — 25 checks, 17 pass / 0 fail / 4 unknown / 4 informational. `records_present`, `schema_conformant`, `vram_arithmetic`, `wilson_min_trials` pass on all 4; `abort_state` pass. The 4 `unknown` are `prompt_tokens_tolerance` ("no trials with both target_tokens and prompt_tokens recorded" — the timing battery does not emit the `target_tokens` field the needle battery does, so the check has nothing to compare; not a regression), the 4 `informational` are `classifier_distribution` `{}` (no needle probes to classify). Source: `eval-harness/inference_research/harness/records/lm-ab-v1/verify_report.md`. `smoke-inference.sh` green after the router returned; dashboard ingest run, 4 `lmab-*` ids exported.

## gemma4-26b-a4b-ladder-v1 (req `req-20260913T070410Z-8045458c075444af`, headless, 2026-09-12 23:42–00:30Z + 2026-09-13 07:04–11:09Z)

WP-3a of the `gemma4-26b-a4b-qat-mtp-ladder` plan: the 6-cell context ladder for `unsloth/gemma-4-26B-A4B-it-qat-GGUF` (UD-Q4_K_XL primary at 32k/64k/128k/256k with the `mtp-gemma-4-26B-A4B-it.gguf` draft, `--spec-type draft-mtp`; a 128k base-decode control without MTP; and a 128k QAT-Q4_0 A/B), f16 KV, `-fa auto`, `-ub 2048`, `--load-mode none`, `--mmproj` loaded, greedy capability arm, **thinking left at Gemma 4's default (on)**. Two windows on `bakeoff-scratch` (`b10534-swap243`) under the `headless` profile: 32k and 64k ran 2026-09-12 23:42–00:06Z before the user paused the window at 00:30Z (GPU needed); the remainder ran 07:04–11:09Z after a state-only `batch.py re-arm --cell` of the SIGTERM-marked 128k-mtp cell and the stale-`running` 128k-base cell. Quiesced baseline 0.62–0.77 GiB; every cell admitted. Queue `queue_state: completed`; 1/6 `completed`, 5/6 `failed`/`degenerate` (see Quality — this is the thinking-cap mechanism, not model degeneracy), no `aborted-hang`/`crashed`; 4 h 28 m of cell wall for the ladder. Records: `eval-harness/inference_research/harness/records/gemma4-26b-a4b-ladder-v1/<cell>/`; state: `eval-harness/inference_research/harness/queues/gemma4-26b-a4b-ladder-v1.state.json`; load probes (by body): `records/gemma4-26b-a4b-ladder-v1/probe-gemma4-26b-qat-mtp/` (`draft_n 117/88`), `probe-gemma4-26b-q40-mtp/` (`draft_n 48/33`).

**Memory-state flag (mandatory, every row):** all 6 cells ran at RAM state B (2×32 GB EXPO 6000 MT/s, unchanged since `3594263`). Unlike the dense ladders above this one is **RAM-state-sensitive**: every cell offloads routed-expert tensors to host RAM (`-ncmoe` 14/14/18/18/18/24 per rung), so decode here is partly host-bandwidth-bound.

| Cell | Quant | Context | Spec | `-ncmoe` | RAM state | Wall | VRAM loaded | Decode (probes) | Decode (timing, cold/hot/hot) | Prefill | correct / trunc / wrong / degenerate | Outcome |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| g26-qat-c32k-f16-mtp | UD-Q4_K_XL | 32k | MTP | 14 | B (EXPO 6000) | 8 m | 12.74 GiB | 68.8 t/s | 71.2 / 74.2 / 75.7 t/s | 2356 t/s | 17 / 10 / 0 / 0 | completed |
| g26-qat-c64k-f16-mtp | UD-Q4_K_XL | 64k | MTP | 14 | B (EXPO 6000) | 16 m | 13.61 GiB | 63.3 t/s | 72.9 / 73.8 / 75.9 t/s | 1988 t/s | 12 / 12 / 1 / 2 | failed (degenerate) |
| g26-qat-c128k-f16-mtp | UD-Q4_K_XL | 128k | MTP | 18 | B (EXPO 6000) | 41 m | 13.59 GiB | 49.8 t/s | 66.4 / 61.2 / 73.1 t/s | 1441 t/s | 13 / 13 / 0 / 1 | failed (degenerate) |
| g26-qat-c128k-f16-base | UD-Q4_K_XL | 128k | base | 18 | B (EXPO 6000) | 41 m | 12.61 GiB | 34.2 t/s | 38.3 / 39.3 / 39.3 t/s | 1471 t/s | 13 / 10 / 0 / 4 | failed (degenerate) |
| g26-q40-c128k-f16-mtp | QAT-Q4_0 | 128k | MTP | 18 | B (EXPO 6000) | 41 m | 13.93 GiB | 49.3 t/s | 67.9 / 73.7 / 67.8 t/s | 1453 t/s | 9 / 16 / 1 / 1 | failed (degenerate) |
| g26-qat-c256k-f16-mtp | UD-Q4_K_XL | 256k | MTP | 24 | B (EXPO 6000) | 121 m | 13.55 GiB | 36.0 t/s | 58.1 / 56.2 / 47.1 t/s | 891 t/s | 8 / 15 / 0 / 4 | failed (degenerate) |

Cell ids (in table order): `g26-qat-c32k-f16-mtp-ctkf16-ctvf16-faauto-c32768-043ba5a9`, `g26-qat-c64k-f16-mtp-ctkf16-ctvf16-faauto-c65536-02135724`, `g26-qat-c128k-f16-mtp-ctkf16-ctvf16-faauto-c131072-398b1f3f`, `g26-qat-c128k-f16-base-ctkf16-ctvf16-faauto-c131072-9ee03266`, `g26-q40-c128k-f16-mtp-ctkf16-ctvf16-faauto-c131072-2bd65ba0`, `g26-qat-c256k-f16-mtp-ctkf16-ctvf16-faauto-c262144-89c80044`.

Column semantics as the minicpm5 section: "Decode (probes)" is the median `server_eval_tok_s` over the 27 needle probes with the full KV attached; "Decode (timing)" is the three fixed-short-prompt rounds (33-token prompt, 64-token cap). TTFT not recorded for long-context prefill (schema). **MTP acceptance is not persisted per probe** by the schema-v2 record (no `draft_n` field on `longcontext_probe`/`timing_round` rows); the two load probes above carry it (`draft_n 117/88` ≈ 75% at 32k, `48/33` ≈ 69% for Q4_0), and the WP-2b spike's `draft_n 6/6`. The 128k MTP-vs-base pair is the mode-independent read of what MTP buys: **1.46× decode with the 125k KV attached (49.8 vs 34.2 t/s) and 1.7–1.9× context-free (66–73 vs 38–39 t/s)**, at +0.98 GiB VRAM for the draft.

**Quality — NOT a recall measurement; these rows measure the thinking budget.** Gemma 4 reasons by default and every probe carried a `reasoning_text` channel. The battery's response cap (256 tokens; 768 for `multi_needle`) counts thinking tokens, so the model routinely spent the cap thinking and never reached the answer: `finish_reason: length` on 10/27 (32k), 15/27 (64k), 14/27 (128k-mtp), 14/27 (128k-base), 18/27 (q40), 19/27 (256k). The classifier scores that shape `truncated(benign)` — unmeasurable, deliberately not degeneracy evidence (`longcontext_classifier.py:170-180`). Separately, the classifier's **repetition** rule scores `reasoning_text + content_text` combined (`:116`) and so fires on a truncated *thinking* stream (every degenerate sample here is `shape: repetition` with `budget_exhausted_in_reasoning: true`, `content_channel_never_reached: true`); `cell_outcome` fails a cell on any degenerate sample (`cell_outcome.py:120-131`), which is why 5/6 cells are `failed (degenerate)` on 1–4 samples each. The `correct` counts (17 → 12 → 13 → 8 across the QAT MTP rungs) are the probes where the model finished thinking inside the cap and then answered right — a lower bound on recall, not an estimate of it. The 2 `wrong` verdicts (64k, q40) are genuine. **Recall is measured by v2** (`gemma4-26b-a4b-ladder-v2`, `--reasoning off`, next section).

**Speed and VRAM — valid, mode-independent.** Prefill halves per context doubling as expected (2356 → 1988 → 1441 → 891 t/s) and is quant-independent at 128k (QAT-Q4_0 1453 vs UD-Q4_K_XL 1441). Decode with the KV attached: 68.8 → 63.3 → 49.8 → 36.0 t/s (MTP) across 32k → 256k; the 256k timing rounds' third-round dip (47 t/s) is a single-round outlier. Live VRAM 12.6–13.9 GiB on every rung against the ≈14.8 GiB headless budget — the `-ncmoe` step-ups (14 → 18 → 24) hold each rung's footprint roughly flat while the KV grows (KV at 256k ≈ 5.4 GiB, SWA-aware). The fit math under-predicts the live figure by ~1.0–1.2 GiB (compute buffers at `-ub 2048`), the same gap WP-2 noted; no rung needed a live step-up, and `-ncmoe 24` at 256k leaves ≈1 GiB — the reason the v2 queue keeps the same pins. QAT-Q4_0 vs UD-Q4_K_XL at 128k: same speed within noise (49.3 vs 49.8 t/s), +0.34 GiB VRAM, fewer `correct` (9 vs 13) — but with thinking on that gap is a thinking-length difference as much as a quality one; v2 decides.

**Verifier:** exit 1, solely from the carried `prompt_tokens_tolerance` calibration check on all 6 cells (Gemma 4's tokenizer lands the haystack 11–15% over target: 30,966 vs 27,852 at 32k; 63.1–63.2k vs 55,705 at 64k; 126.9–128.4k vs 111,411 at 128k; 251,673 vs 222,822 at 256k — every prompt still under its `-c`, no probe context-truncated). `records_present`, `schema_conformant`, `vram_arithmetic` (ratios 0.69–0.86) and `wilson_min_trials` pass on all 6; `abort_state` pass. Totals: 37 checks, 25 pass / 6 fail / 0 unknown / 6 informational. Dashboard: ingested via the operator command (`docker exec inference-dashboard bun run apps/api/src/ingest/cli.ts`); all six `g26-*` ids present in `/api/export/scoreboard-capture`. Source: `eval-harness/inference_research/harness/records/gemma4-26b-a4b-ladder-v1/verify_report.md`.

## gemma4-26b-a4b-ladder-v2 (req `req-20260913T110938Z-222cec187aa84203`, headless, 2026-09-13 11:10–15:14Z)

WP-3b of the `gemma4-26b-a4b-qat-mtp-ladder` plan: the v1 ladder re-run with **thinking off** — same six cells, same model files, same `-ncmoe` pins, the only change `--reasoning off` in every `server_flags` (pinned by the WP-2b spike, `records/gemma4-26b-a4b-ladder-v2/probe-gemma4-26b-qat-nothink/`). One window on `bakeoff-scratch` (`b10534-swap243`) under the `headless` profile, baseline 0.59 GiB, every cell admitted. Queue `queue_state: completed`; 4/6 `completed`, 2/6 `failed`/`needle_failure`, no `aborted-hang`/`crashed`; 4 h 04 m of cell wall. Records: `eval-harness/inference_research/harness/records/gemma4-26b-a4b-ladder-v2/<cell>/`; state: `eval-harness/inference_research/harness/queues/gemma4-26b-a4b-ladder-v2.state.json`.

**Memory-state flag (mandatory, every row):** all 6 cells ran at RAM state B (2×32 GB EXPO 6000 MT/s, unchanged since `3594263`); RAM-state-sensitive for the same `-ncmoe` reason as v1.

| Cell | Quant | Context | Spec | `-ncmoe` | RAM state | Wall | VRAM loaded | Decode (probes) | Decode (timing, cold/hot/hot) | Prefill | correct / trunc / wrong / degenerate | Outcome |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| g26nt-qat-c32k-f16-mtp | UD-Q4_K_XL | 32k | MTP | 14 | B (EXPO 6000) | 6 m | 12.60 GiB | 73.1 t/s | 56.5 / 51.3 / 70.2 t/s | 2418 t/s | **27 / 0 / 0 / 0** | completed |
| g26nt-qat-c64k-f16-mtp | UD-Q4_K_XL | 64k | MTP | 14 | B (EXPO 6000) | 14 m | 13.48 GiB | 66.3 t/s | 50.1 / 58.4 / 63.2 t/s | 2005 t/s | **27 / 0 / 0 / 0** | completed |
| g26nt-qat-c128k-f16-mtp | UD-Q4_K_XL | 128k | MTP | 18 | B (EXPO 6000) | 37 m | 13.59 GiB | 51.3 t/s | 51.5 / 64.2 / 55.3 t/s | 1458 t/s | 22 / 0 / 5 / 0 | failed (needle_failure) |
| g26nt-qat-c128k-f16-base | UD-Q4_K_XL | 128k | base | 18 | B (EXPO 6000) | 36 m | 12.61 GiB | 35.4 t/s | 39.6 / 40.0 / 39.0 t/s | 1469 t/s | 26 / 0 / 1 / 0 | completed |
| g26nt-q40-c128k-f16-mtp | QAT-Q4_0 | 128k | MTP | 18 | B (EXPO 6000) | 38 m | 13.76 GiB | 55.2 t/s | 56.0 / 49.7 / 45.0 t/s | 1427 t/s | 25 / 0 / 2 / 0 | failed (needle_failure) |
| g26nt-qat-c256k-f16-mtp | UD-Q4_K_XL | 256k | MTP | 24 | B (EXPO 6000) | 114 m | 13.56 GiB | 38.1 t/s | 42.4 / 48.6 / 48.5 t/s | 914 t/s | 23 / 0 / 4 / 0 | completed |

Cell ids (in table order): `g26nt-qat-c32k-f16-mtp-ctkf16-ctvf16-faauto-c32768-887b1d4e`, `g26nt-qat-c64k-f16-mtp-ctkf16-ctvf16-faauto-c65536-e2862bd9`, `g26nt-qat-c128k-f16-mtp-ctkf16-ctvf16-faauto-c131072-8b16b9dc`, `g26nt-qat-c128k-f16-base-ctkf16-ctvf16-faauto-c131072-8f9356bd`, `g26nt-q40-c128k-f16-mtp-ctkf16-ctvf16-faauto-c131072-f55449e1`, `g26nt-qat-c256k-f16-mtp-ctkf16-ctvf16-faauto-c262144-c14c8df3`. Column semantics as the v1 section; MTP acceptance likewise not persisted per probe.

**Quality — this IS the recall measurement.** 162/162 probes ended `finish_reason: stop` with a median 10–11 completion tokens, 0 truncated, 0 degenerate: `--reasoning off` removed the thinking-cap artefact entirely. Recall on the QAT UD-Q4_K_XL MTP rungs: **27/27 at 32k, 27/27 at 64k, 22/27 at 128k, 23/27 at 256k**. Every miss is at the two harder tasks — `multi_needle` (3 at 128k-mtp, 1 at q40) and `passage_qa` (2 at 128k-mtp, 1 at 128k-base, 1 at q40, all 4 at 256k); `single_needle` is 9/9 on every cell at every position. The two `failed (needle_failure)` outcomes are the harness rule that fails a cell on ANY wrong `NEEDLE_RECALL_TASKS` sample (`cell_outcome.py:132`) — `multi_needle` is a needle-recall task, `passage_qa` is not, which is why 128k-base (1 `passage_qa` miss) and 256k (4 `passage_qa` misses) are `completed` while 128k-mtp and q40 (each with `multi_needle` misses) are `failed`. Read the counts, not the flag. At 128k the MTP arm (22/27) trails the base arm (26/27) by 4 probes on n=1 trials; greedy MTP verification is exact in principle, so the gap is numerics/tie-breaking noise on a small n, not a claim that MTP costs recall — treat 22–26/27 as the 128k band. QAT-Q4_0 at 128k (25/27) sits inside that band at the same speed and +0.17 GiB, so the Q4_0 A/B does not separate the quants on recall either.

**v1 vs v2 at matched rungs (thinking on → off).** Prefill identical within noise (2356/2418, 1988/2005, 1441/1458, 891/914 t/s) and VRAM identical to ±0.15 GiB — the flag changes the chat template, not the graph. Decode with the KV attached is 4–12% higher with thinking off (68.8→73.1, 63.3→66.3, 49.8→51.3, 34.2→35.4, 49.3→55.2, 36.0→38.1 t/s), consistent with MTP draft acceptance being higher on short, deterministic answers than on long reasoning streams. Wall per cell fell 6–28% (8→6, 16→14, 41→37, 41→36, 41→38, 121→114 min) because the decode phase shrank from ~256 thinking tokens to ~11 answer tokens per probe; prefill dominates at every rung. MTP over base at 128k with thinking off: **1.45× decode with the KV attached (51.3 vs 35.4 t/s)**, matching v1's 1.46× — the mode-independent number WP-4 quotes.

**Serving read (input to WP-4).** The QAT UD-Q4_K_XL + MTP recipe is clean through 64k (27/27 twice) and holds a 22–26/27 band at 128k and 23/27 at 256k with `single_needle` perfect everywhere; every rung fits the headless budget with ≥0.9 GiB to spare at the pinned `-ncmoe`, and `-ncmoe 24` at 256k costs 38 t/s decode against 51 t/s at 128k. The 128k rung (`-ncmoe 18`, 13.6 GiB, 51 t/s, ~1.46k t/s prefill) is the served-entry candidate; 256k is a working rung, not a free one.

**Verifier:** exit 1, solely from the carried `prompt_tokens_tolerance` calibration check on all 6 cells (same 11–15% tokenizer overshoot as v1: 30,897 at 32k; 62.9–63.0k at 64k; 126.9–127.9k at 128k; 245,233 at 256k — every prompt under its `-c`). `records_present`, `schema_conformant`, `vram_arithmetic` (ratios 0.70–0.86) and `wilson_min_trials` pass on all 6; `abort_state` pass. Totals: 37 checks, 25 pass / 6 fail / 0 unknown / 6 informational. Dashboard: ingested via the operator command; all six `g26nt-*` ids (and v1's six `g26-*`) present in `/api/export/scoreboard-capture`. `llama/smoke-inference.sh` green after the router returned. Source: `eval-harness/inference_research/harness/records/gemma4-26b-a4b-ladder-v2/verify_report.md`.

## minicpm5-2b-4gb-fit spike (scratch, outside the harness, 2026-10-18/19 00:26–00:53Z)

**Question (user, 2026-10-18):** which MiniCPM5-2B weight quant + KV cache type + context fits a **3584 MiB** VRAM envelope (4 GB cards), and does quantized KV cost recall? The full-harness ladder planned for this (the `minicpm5-2b-4gb-fit-ladder` plan, 13 cells, ~5.5 h) was dropped unexecuted in favour of this fast test. **No harness records, no dashboard ingest.** Scripts and raw data: a scratch directory (untracked: `fast.py`, `grid.sh`, `fast.jsonl`, `grid.txt`).

**Setup.** Weights: `bartowski/MiniCPM5-2B-GGUF` imatrix quants under `/models/bartowski/MiniCPM5-2B-GGUF/` (Q8_0 2679712992, Q6_K 2107305184, Q5_K_M 1920175328, Q4_K_M 1615826144, IQ4_XS 1463942368, Q3_K_M 1236085984 B). Image `b10534-swap243`, bare `llama-server -ngl 99 -fa on --jinja -np 1`, greedy (`temperature 0`, `top_k 1`), thinking off via `chat_template_kwargs`. RAM state B. The GPU tier was stopped for the 26-minute run (bake-off lock held).

**Method: one prefill per config, cached questions.** Each config prefills one seeded, varied-filler haystack of 0.9 × `-c` (115,798 tokens at 128k, 57,865 at 64k) once. It then asks 9 questions over the same cached prefix: 7 single-needle questions at depths 0.05–0.95 (five near-identical "vault access code" needles plus two other fact types), and 2 two-hop questions. Each question after the first prefilled only 42 new tokens (`cache_prompt`, single slot). Scored on correctness plus answer-token logprob confidence (geometric-mean and minimum per config, via `logprobs`). A config takes ~30 s at 64k and ~90–175 s at 128k, against the harness's 15 / 50 min per cell for 27 independent prefills. The harness's 3 greedy trials are redundant by construction.

**Fit is measured, not modelled.** llama.cpp's own device-memory projection (`common_params_fit_impl: projected to use N MiB`, `-lv 9`) was swept over 6 quants × {f16, q8_0/q8_0, q8_0/q4_0, q4_0/q4_0} × {32k, 48k, 64k, 96k, 128k}, 120/120 points. It matches ladder-v1's measured VRAM delta within 1.3% (Q4_K_M c32k f16: 2812 MiB projected for bartowski, 2776 MiB measured for openbmb's slightly smaller file). Measured usage sits below weights + KV because the token embedding stays in host memory. KV per token at f16 is 43,008 B.

| Quant | f16 | k8v8 | k8v4 | k4v4 | max ctx in 3584 MiB (f16 / k8v8 / k8v4 / k4v4) |
| --- | --- | --- | --- | --- | --- |
| Q8_0 | 5075 / 7827 | 3815 / 5307 | 3479 / 4635 | 3143 / 3963 | 29k / 54k / 69k / 98k |
| Q6_K | 4591 / 7343 | 3331 / 4823 | 2995 / 4151 | 2659 / 3479 | 40k / 74k / 96k / 128k |
| Q5_K_M | 4447 / 7199 | 3187 / 4679 | 2851 / 4007 | 2515 / 3335 | 43k / 81k / 104k / 128k |
| Q4_K_M | 4188 / 6940 | 2928 / 4420 | 2592 / 3748 | 2256 / 3076 | 49k / 92k / 118k / 128k |
| IQ4_XS | 4051 / 6803 | 2791 / 4283 | 2455 / 3611 | 2119 / 2939 | 53k / 98k / 126k / 128k |
| Q3_K_M | 3826 / 6578 | 2566 / 4058 | 2230 / 3386 | 1894 / 2714 | 58k / 107k / 128k / 128k |

(Cells are projected MiB at 64k / 128k. kXvY = K cache qX_0, V cache qY_0. Max ctx is linear interpolation over the five measured rungs; the full grid is in `grid.txt`.)

**Results.**

| Config | Proj. MiB | Correct | Conf (mean / min) | Prefill | Fits 3584 |
| --- | --- | --- | --- | --- | --- |
| **128k** Q4_K_M f16 (reference) | 6940 | 7/9 | 0.973 / 0.59 | 1374 t/s | no |
| IQ4_XS k4v4 | 2939 | **8/9** | 0.942 / 0.54 | 691 | yes |
| Q5_K_M k4v4 | 3335 | 7/9 | 0.966 / 0.61 | 688 | yes |
| Q6_K k4v4 | 3479 | 7/9 | 0.952 / 0.56 | 680 | yes |
| Q3_K_M k4v4 | 2714 | 7/9 | 0.977 / 0.65 | 680 | yes |
| Q4_K_M k8v4 | 3748 | 7/9 | 0.946 / 0.52 | 693 | no |
| Q4_K_M k4v4 | 3076 | **6/9** | 0.970 / **0.42** | 690 | yes |
| **64k** Q8_0 f16 (reference) | 5075 | 7/9 | 0.974 / 0.61 | 2385 | no |
| Q5_K_M k8v4 | 2851 | **9/9** | 0.980 / 0.52 | 1289 | yes |
| Q3_K_M k8v4 | 2230 | 8/9 | 0.982 / 0.80 | 1245 | yes |
| IQ4_XS k8v4 | 2455 | 8/9 | 0.964 / 0.44 | 1288 | yes |
| Q4_K_M f16 | 4188 | 7/9 | 0.983 / 0.72 | 2341 | no |
| Q4_K_M k8v8 | 2928 | 7/9 | 0.984 / 0.74 | 1323 | yes |
| Q4_K_M k8v4 | 2592 | 7/9 | 0.989 / 0.80 | 1287 | yes |
| Q4_K_M k4v4 | 2256 | 7/9 | 0.994 / 0.90 | 1274 | yes |
| Q6_K k8v4 | 2995 | 7/9 | 0.976 / 0.66 | 1262 | yes |
| Q8_0 k8v4 | 3479 | 7/9 | 0.983 / 0.73 | 1309 | yes |

**Reading.**
- **7/9 is the model's ceiling on this battery, not a quantization effect.** Both f16 references, and nearly every config, miss the same two questions:
  - the Thornfield vault code (answered with the Larkspur vault's code, a distractor confusion between near-identical needles);
  - the courier → call-sign two-hop (answered "Teodor Vance", stopping at hop one).
- **Quantized KV shows no recall cost this battery can resolve.** The one possible exception is Q4_K_M k4v4 at 128k: one extra miss (Wexley → Larkspur code) and the run's lowest minimum confidence. At 64k every quantized config matches or beats its reference. With 9 questions per config, a ±1 difference is within greedy-perturbation noise; nothing here is a Wilson-bounded ranking.
- **The real cost of quantized KV on Vulkan is prefill: roughly halved** (128k 1374 → ~690 t/s; 64k ~2360 → ~1280 t/s), uniformly across quants and KV types. This agrees with `docs/gfx1201-kv-fa-mtp-findings.md` (Vulkan quantized-KV FA −29% to −63% at depth; HIP flat). Asymmetric k8v4 runs the non-fused attention path there, and here it showed the same prefill as k4v4/k8v8. Decode figures (55–105 t/s) come from 2–24-token answers and are too noisy to rank.
- **No f16-KV configuration reaches 64k inside 3584 MiB.** The largest are Q3_K_M ~58k, IQ4_XS ~53k and Q4_K_M ~49k. Extrapolating, IQ2_M (0.97 GB) would land at ~3570 MiB at 64k, inside the envelope by about 14 MiB, at 2-bit weights on a 2B model. Not fetched or measured.

**4 GB-card candidates (3584 MiB).**
- **Full 128k:** IQ4_XS k4v4 (2939 MiB, best scorer at 128k, most headroom), or Q5_K_M k4v4 (3335 MiB) for more weight precision.
- **64k:** Q5_K_M k8v4 (2851 MiB, the only 9/9).
- **f16 KV, for full-speed prefill at shorter context:** IQ4_XS ~53k or Q4_K_M ~49k. This is the chat-model trade: half the context of k4v4 for twice the prefill speed.

**Decode follow-up (2026-10-19 01:08–01:23Z, same setup, `decode.py` / `decode.jsonl`).** The recall run's answers were 2–24 tokens, so its decode figures were noise. This run forces exactly 512 generated tokens (`ignore_eos`) three times per config over the cached haystack (the first pays prefill, the next two are fully cached; the three agree within ±3%), plus one 512-token short-prompt generation at near-zero depth.

| Config | Proj. MiB | Depth | Decode at depth (median of 3) | vs f16 KV | Short-prompt decode | Prefill |
| --- | --- | --- | --- | --- | --- | --- |
| IQ4_XS k4v4 128k | 2939 | 115.5k | **83.8 t/s** | +8% | 186 | 695 |
| IQ4_XS f16 128k | 6803 | 115.5k | 77.7 | — | 198 | 1363 |
| Q5_K_M k4v4 128k | 3335 | 115.5k | **85.6** | +16% | 172 | 691 |
| Q5_K_M f16 128k | 7199 | 115.5k | 73.7 | — | 143* | 1355 |
| Q5_K_M k8v4 64k | 2851 | 57.6k | **113.6** | +9% | 170 | 1287 |
| Q5_K_M f16 64k | 4447 | 57.6k | 104.6 | — | 187 | 2362 |
| Q4_K_M k8v8 64k | 2928 | 57.6k | **119.6** | +9% | 182 | 1335 |
| Q4_K_M f16 64k | 4188 | 57.6k | 109.6 | — | 198 | 2374 |
| IQ4_XS f16 48k | 3363 | 43.1k | **129.1** | — | 204 | 2904 |

(*The Q5_K_M f16 128k short-prompt figure is that config's first request after load and reads low against every other Q5_K_M row; treat it as a warm-up artefact.)

**Reading.** At depth, decode is KV-read-bound, and the smaller quantized cache wins: +8–16% over f16 KV at the same weights and context. The prefill loss (≈ −50%) remains, so quantized KV trades slower time-to-first-token on a long context for faster streaming afterwards. At near-zero depth, quantized and f16 KV decode within noise of each other (170–204 t/s, weight-size-bound). With the KV loaded, these bartowski rows sit at or above ladder-v1's openbmb f16-KV decode (Q4_K_M 108 t/s at 64k, 74 at 128k), consistent within that run's different prompt set. For a chat model, the f16 IQ4_XS 48k config has the fastest decode (129 t/s at 43k depth) and the fastest prefill (2904 t/s) of any candidate, at the cost of capping context at ~48–53k.

**Q6_K follow-up (2026-10-19 03:21–03:30Z, same setup, `q6.py` / `q6.jsonl` / `q6.log`).** External quant-quality research narrowed the serving candidates to Q6_K ("near perfect") and IQ4_XS, and Q6_K was the less-measured of the two. Each config ran the 9-question recall battery over a 0.9 × `-c` haystack, then the decode measurement (3 × 512 tokens over the same cached prefix, plus one short-prompt generation). VRAM is measured: the delta of `mem_info_vram_used` (card1) over a GPU-idle baseline, once after load and as the peak during the run.

| Q6_K config | Projected MiB | VRAM loaded / peak (MiB) | Correct | Conf (mean / min) | Prefill | Decode at depth (median of 3) | Short-prompt decode |
| --- | --- | --- | --- | --- | --- | --- | --- |
| f16 32k | 3215 | 3229 / 3270 | 9/9 | 0.982 / 0.60 | 3458 t/s | 131.8 t/s | 188 |
| f16 40k | ~3559 | 3573 / 3648 | 9/9 | 0.979 / 0.53 | 3076 | 125.1 | 185 |
| k8v8 64k | 3331 | 3346 / 3391 | 7/9 | 0.980 / 0.74 | 1306 | 112.8 | 174 |
| k8v4 64k | 2995 | 3010 / 3056 | 7/9 | 0.976 / 0.66 | 1262 | 112.0 | 169 |
| k8v4 96k | 3573 | 3588 / 3664 | 7/9 | 0.967 / 0.56 | 896 | 96.1 | 169 |
| k4v4 128k | 3479 | 3494 / 3536 | 7/9 | 0.952 / 0.56 | 682 | 84.0 | 170 |

**Reading.**
- **Projection holds:** loaded VRAM is the projection + ~15 MiB, and inference adds a further 40–75 MiB peak. The two edge configs (f16 40k, k8v4 96k) peak ~65–80 MiB over 3584. The envelope is a co-residency goal, not a hard card limit (user, 2026-10-19).
- **The f16 9/9 is a context-length effect, not a KV-type effect.** The 32k/40k haystacks are ~29k/37k tokens. Every 64k/128k config misses the same two questions as the rest of the spike (Thornfield → Larkspur code, courier two-hop stops at "Teodor Vance"), and the f16 references at 64k/128k did too.
- **Q6_K vs IQ4_XS:** at matched context and KV type, decode at depth is within ~2% (128k k4v4 84.0 vs 83.8; f16 40k/48k 125 vs 129). Q6_K costs ~340–540 MiB more and caps f16 KV at ~40k against IQ4_XS's ~48–53k.
- **Sensible Q6_K serving configs:** f16 32k (fastest prefill, 314 MiB headroom at peak); k8v8 64k (middle, ~2.5× slower prefill); k4v4 128k (full context, fits at peak).

**Method note.** A cached-prefix, multi-question battery with logprob confidence answered in 26 minutes what the 27-independent-probe harness battery budgeted 5.5 h for. Recorded as a backlog candidate for the harness's default long-context battery (the initiative backlog Backlog).

## Fit basis (desktop-shared, 2026-07-26 and later)

Moved verbatim from the `llama/config.yaml` residency comments (plan `tn-review-federation-contract-diet` WP-R11). The sets admitted under this basis keep their measured footprints; the rule today is the headless fit gate stated in `llama/config.yaml` above `matrix:`.

### measurement history and 2026-07-26 desktop-shared fit math (config.yaml lines 1041-1112 at 7ad4bd9)

````yaml
#
# ── Measurement history (carried over from the former groups' comments) ──
#
# ── Former `chat` group history ── Under the old `groups:` layout a chat request evicted the
# retrieval models (exclusive: true). The eviction-and-restore cycle was tested at cutover
# (2026-07-26, gemma-4-12B Q4_K_M as the chat member, RX 9070/RADV): two full evict→reload
# cycles, embeddings byte-identical after each reload, ~1.3s retrieval reloads warm, no amdgpu
# errors in the kernel log. Under the matrix a small chat model sits beside retrieval instead.
#
# ── VRAM fit math (host-verified 2026-07-26, no container/model touched to get these numbers) ──
#
# GPU VRAM: `cat /sys/class/drm/card1/device/mem_info_vram_total` = 17,095,983,104 bytes
# = 15.92 GiB / 17.10 GB (RX 9070, matches its 16G nameplate). This is a machine with an active
# interactive desktop session on the SAME gpu, not a headless inference box: at measurement
# time `mem_info_vram_used` = 3,327,463,424 bytes (~3.1 GiB / 3.3 GB), and `fuser /dev/dri/*`
# showed ghostty, firefox, LM Studio, obsidian, and nvtop all holding the render node. So real
# free VRAM at request time is ~12.8 GiB / 13.8 GB, not the full nameplate figure — and
# matrix eviction only stops THIS router's own children; it cannot and does not free VRAM held
# by other GPU clients on the host. The math below uses both figures: nameplate total (an upper
# bound assuming nothing else is using the GPU) and the measured free-now figure (the realistic
# bound on this desktop-shared host).
#
# Per-model weights are exact file sizes (`stat -c %s`) on the candidate GGUFs already on disk
# (paths below mapped at measurement time to `~/.lmstudio/models/<publisher>/<repo>/…`; the
# GGUF-home move has since completed, and the host layout is now
# `$MODELS_DIR/<publisher>/<repo>/…`). KV cache is computed from each GGUF's own
# header metadata (block count, per-layer attention.head_count_kv,
# attention.key_length/value_length, attention.sliding_window — read directly, no model
# loaded) at f16 KV (llama.cpp's default cache type, unquantized) and is SWA-aware: gemma4
# declares a per-layer sliding_window (1024
# tokens) and llama.cpp allocates the reduced cache size for the majority of layers that use it,
# not the full requested context — only the minority "global" layers (the ones with a markedly
# smaller head_count_kv in the GGUF metadata) scale with the full context size.
#
# - gemma-4-12B-it-Q4_K_M (IN, cutover-tested): weights 7,381,384,864 B = 6.87 GiB / 7.38 GB.
#   48 layers (40 local @ head_count_kv=8 capped at the 1024-token sliding window, 8 global @
#   head_count_kv=1 scaling with context), key/value head dim 512. At the configured -c 32768,
#   SWA-aware KV ≈ 1.12 GiB / 1.21 GB → weights+KV ≈ 8.0 GiB / 8.6 GB. Comfortably under BOTH
#   the nameplate total and the measured ~12.8 GiB free-now, leaving ~4.8 GiB for the
#   compute/graph buffer even on this desktop-shared host.
# - NVIDIA-Nemotron-3-Nano-4B-UD-Q4_K_XL (IN, small/fast option; weights upgraded 2026-08-25
#   from lmstudio Q4_K_M — see the registry note, plans/long-context-serving-default.md WP-2):
#   weights 3,133,118,624 B = 2.92 GiB / 3.13 GB. `nemotron_h` is a hybrid Mamba/attention
#   architecture — only 4 of its 42 layers are real attention (head_count_kv=8, head dim 128,
#   blocks 12/17/24/32); the other 38 are SSM/conv state layers whose per-token state is
#   ~constant in sequence length, not a KV cache in the usual sense, and this arch carries no
#   sliding_window metadata. KV ≈ 16 KiB/token (4 layers × 8 heads × 256 dims × f16).
#   Live-measured 2026-08-25 at the landed -c 131072: total footprint ≈5.5 GB used
#   (weights+KV+buffers), >9 GB free — needle-at-depth recall exact at a real 117,982-token
#   prompt (90% fill), prefill 2,353 t/s. 256k VALID: at -c 262144 footprint ≈7.9 GB,
#   >7 GB free, recall exact at a real 234,542-token prompt (89.5%), prefill 1,649 t/s —
#   262144 is a valid config for this alias; 131072 is the serving default per plan. The GGUF
#   header claims context_length=1048576 (both lmstudio and unsloth conversions); the NVIDIA
#   base config says max_position_embeddings=262144 — targets clamped to the smaller. Note:
#   this model routinely returns its answer in `reasoning_content` with empty `content` on
#   terse factual asks — count both channels before calling a response empty.
# - gemma-4-26B-A4B-it-QAT-Q4_0 (OUT — for now): weights 14,439,362,752 B = 13.45 GiB /
#   14.44 GB. That number ALONE already exceeds the measured ~12.8 GiB free-now on this
#   desktop-shared host, before any KV cache or compute/graph buffer is added. Even against the
#   full 15.92 GiB nameplate total (i.e. only if every other GPU client on the host were closed
#   first), weights + SWA-aware KV at a modest -c 8192 land around 14.0 GiB, leaving well under
#   2 GiB for the compute buffer — too thin a margin to add blind. Revisit if this box becomes
#   dedicated/headless (removing the ~3.3 GB desktop baseline), or under a more aggressive quant
#   (Q2_K/Q3) that shrinks the weights figure materially.
# - 27B (Qwen3.6-27B-Q4_K_M, 16,547,398,784 B = 15.41 GiB/16.55 GB), 31B
#   (gemma-4-31B-it-QAT-Q4_0, 17,651,000,768 B = 16.44 GiB/17.65 GB), 35B-A3B
#   (Qwen3.6-35B-A3B-Q4_K_M, 21,166,757,728 B = 19.71 GiB/21.17 GB) — all OUT, per the plan's
#   expectation, but on measured weight sizes rather than an assumed 16G ceiling: 27B's weights
#   alone leave only 0.5 GiB against the full 15.92 GiB nameplate before any KV/compute buffer;
#   31B's and 35B-A3B's weights alone already exceed the card's total nameplate capacity, i.e.
#   they cannot load fully-offloaded on this GPU regardless of context size or what else is
#   running.
````
