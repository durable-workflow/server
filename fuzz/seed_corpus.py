#!/usr/bin/env python3
"""Seeds `fuzz/corpus/<target>/` from `formal/vectors/codec-value-v1.json` and past regression inputs (Server #1959).

Standard library only.
"""

from __future__ import annotations

import base64
import hashlib
import json
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CORPUS_ROOT = ROOT / "fuzz" / "corpus"
CODEC_VECTORS = ROOT / "formal" / "vectors" / "codec-value-v1.json"


def write_seed(target: str, payload: bytes) -> None:
    directory = CORPUS_ROOT / target
    directory.mkdir(parents=True, exist_ok=True)
    digest = hashlib.sha256(payload).hexdigest()[:16]
    (directory / digest).write_bytes(payload)


def seed_codec_targets() -> None:
    if CODEC_VECTORS.exists():
        data = json.loads(CODEC_VECTORS.read_text(encoding="utf-8"))
        for bucket in ("valid", "invalid", "noncanonical"):
            for entry in data.get(bucket, []):
                b64 = entry.get("wire_base64")
                if isinstance(b64, str):
                    write_seed("fuzz_avro_binary", b64.encode("utf-8"))
                    try:
                        write_seed("fuzz_avro_binary", base64.b64decode(b64))
                    except Exception:
                        pass
        for bucket in ("valid", "avro_json_ingress", "avro_json_invalid"):
            for entry in data.get(bucket, []):
                text = entry.get("avro_json")
                if isinstance(text, str):
                    write_seed("fuzz_avro_json", text.encode("utf-8"))


def seed_protected_envelope() -> None:
    # ProtectedValue v1 header + algorithm + key_id + nonce + minimal 16-byte ciphertext.
    header = bytes([0xC3, 0x01, 0x0B, 0xA7, 0x0C, 0x3F, 0xD6, 0xC3, 0x11, 0xCA])
    alg = b"xchacha20poly1305-ietf"
    key_id = b"key.v1:rotation"
    valid_raw = (
        header
        + bytes([0x02])  # dw_protected = 1 (zigzag 2)
        + bytes([len(alg) * 2]) + alg
        + bytes([len(key_id) * 2]) + key_id
        + bytes([24 * 2]) + (b"\x00" * 24)
        + bytes([16 * 2]) + (b"\x00" * 16)
    )
    for sample in (b"", header, valid_raw, valid_raw[:-1], valid_raw + b"\x00", base64.b64encode(valid_raw)):
        write_seed("fuzz_protected_envelope", sample)


def seed_visibility_query() -> None:
    # Includes #1856 multibyte UTF-8 regression cases.
    samples = [
        "",
        "WorkflowType = 'echo' AND Status = 'running'",
        "Priority >= 10 OR Owner IN ('alice', 'bob')",
        "NOT Active = true AND StartTime > '2026-01-01T00:00:00Z'",
        "a €",
        "😀 NOT b",
        "😀a = 1",
        "Field € = 1",
        "NOT NOT NOT NOT NOT NOT a = 1",
        "Customer IN (1, 2, 'three', true, 4.5)",
    ]
    for sample in samples:
        write_seed("fuzz_visibility_query", sample.encode("utf-8"))


def seed_schedule_cron() -> None:
    samples = [
        "* * * * *",
        "*/5 9-17 * * 1-5",
        "0 0 29 2 *",
        "0 0 L * *",
        "0 0 15W * *",
        "0 0 * * 5#3",
        "@daily",
        "@hourly",
        "? * * * *",
        "0 0 ? * ?",
        "60 25 32 13 8",
        "*/-1 * * * *",
    ]
    for sample in samples:
        write_seed("fuzz_schedule_cron", sample.encode("utf-8"))


def main() -> int:
    seed_codec_targets()
    seed_protected_envelope()
    seed_visibility_query()
    seed_schedule_cron()
    for target in sorted(p.name for p in CORPUS_ROOT.iterdir() if p.is_dir()):
        count = sum(1 for _ in (CORPUS_ROOT / target).iterdir())
        print(f"seeded {target}: {count} files")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
