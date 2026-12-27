---
name: metal-lm-tuning
description: Guidance for running, benchmarking, quantizing, and tuning local Apple Silicon models with metal-lm.
---

# metal-lm Tuning

Tips for working with the local `metal-lm` inference engine (`/Users/jacobogle/Development/metal-lm`):

- **Default model store**: `~/.metal-lm/models` (override with `METAL_LM_MODELS_DIR`).
- **Quantization**: Use Q4_G64 for fast Apple Silicon decode (~3.55x smaller than BF16, ~146-200 tok/s on M4).
- **Context reuse**: Keep the system prompt and tool schemas stable across turns so `metal-lm`'s LCP KV-cache prefix reuse hits at high percentages.
- **Serving**: `metal-lm serve <model> --port 8080 --max-ctx 16384` runs an OpenAI-compatible server that `velox --server http://127.0.0.1:8080` can connect to.
- **Health check**: Run `metal-lm doctor` or `velox doctor` to verify `libmetal_lm.dylib` and GPU working-set memory.
