# llama/strata — Strata run configs

Bind-mounted read-only into `inference-engine-llama` at `/app/strata` (configs are mounted, never baked). Each file is one Strata run config, launched from `config.yaml` as `strata-server --port ${PORT} --run-config /app/strata/<model>.json` (`llama/strata-server`).

Schema: Strata's own run-config JSON (`exe`, `args`, `cwd`, `tokenizer`, `model_name`, `arch`, optional `vision` block), as read by Strata's `terminal/serve/server.py`. In the served image the paths are `/opt/strata/bin/strata` (`exe`), `/opt/strata/terminal` (`cwd`), `/opt/strata/bin/strata-vision-hip` and `/opt/strata/bin/strata-vision` (vision `exe` / `cpu_exe`); prepared model files live under `/models/strata/qwen4/<model>/` (the private prep recipe). `args` must name an explicit `--ple-gguf` source: the trunk view carries no PLE tensor, and the launcher refuses a config without one or naming any missing file.

Plan `strata-qwen4-serving` WP-3 adds the per-model files.
