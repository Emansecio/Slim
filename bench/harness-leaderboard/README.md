# Harness Leaderboard Discriminating Benchmark Panel

Minimal 12-task panel derived from Harness Leaderboard `v0.1.20` trajectory forensics (131,631 trials, Terminal-Bench 2.1 + DeepSWE v1.1). These tasks exhibit the largest empirical separation across harnesses and directly stress the fixes in Slim's P0-P3 upgrade:

- **Daemon persistence & timeout cleanup (P0 #2):** `pypi-server`, `kv-store-grpc`, `hf-model-inference`, `mailman`
- **Reasoning replay & high output-token generation (P0 #1, P1 #5):** `adaptive-rejection-sampler`, `caffe-cifar-10`, `financial-document-processor`
- **Long-horizon compaction, cache hygiene & multi-file verification (P0 #3, P1 #4, P2 #6-#9):** `textual-kitty-key-phases`, `testem-bail-on-test-failure`, `pebble-durability-wait-apis`, `katex-multicolumn-array-spans`, `tengo-destructuring-bindings`

## Recommended Slim Headless Invocation

```sh
SLIM_CONTEXT_WINDOW_TOKENS=200000 \
SLIM_HIDE_TODO=1 \
slim --headless \
  --provider openai-compatible \
  --endpoint "$OPENAI_BASE_URL" \
  --model "$MODEL_ID" \
  --effort high \
  --verify-before-finish \
  --prompt "$TASK_PROMPT"
```

## Running with Harbor

Use `tasks.json` to filter Terminal-Bench 2.1 and DeepSWE v1.1 runs in Harbor (`harbor run`) across 3 attempts per task, tracking `pass_mean3`, `pass_all3`, `cost_per_pass`, `cached_tokens / input_tokens`, and wall-clock timeouts.
