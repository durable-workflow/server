# Formal model

Lean 4 model of the Server's protocol, with machine-checked proofs and the
conformance vectors it generates. What is and is not proven:
[docs/formal-verification.md](../docs/formal-verification.md).

```bash
lake build                                        # checks every proof
lake exe vectors codec > vectors/codec-value-v1.json
lake exe vectors history > vectors/history-v1.json
lake exe vectors lease-extended > vectors/lease-extended-v1.json
lake exe trace_check --require-all-models traces/soak-sample.trace  # replays history, receipt, and lease traces
python3 scripts/check_mutations.py                # verifies spec & vector mutations fail
```
