# Coverage-guided fuzzing (`cargo-fuzz`)

Standalone libFuzzer harness crate for the Server's pure codecs and ingress
parsers (Server #1959). See [docs/fuzzing-and-kani.md](../docs/fuzzing-and-kani.md)
for full usage, seed generation, and Kani bounded proofs.

```bash
python3 fuzz/seed_corpus.py
cargo +nightly fuzz run fuzz_avro_binary -- -max_total_time=30
```
