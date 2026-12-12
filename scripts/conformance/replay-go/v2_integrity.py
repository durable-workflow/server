"""Offline v2 history-export checksum, as the Server computes it.

`json-recursive-ksort-v1` is PHP's json_encode of the export without its
integrity block, with object keys sorted recursively, unescaped slashes,
escaped Unicode and preserved zero fractions (the native
`bundle_verifier::canonical_json`). It reads the retained bytes exactly, so
it verifies exports whose empty strings an HTTP import would normalize.
"""

import hashlib
import json
import math


def _key(text):
    digits = text[1:] if text.startswith("-") else text
    if text == "0" or (digits and not digits.startswith("0") and digits.isdigit()):
        return int(text)
    return text


def _php(value):
    if isinstance(value, dict):
        return [(_key(key), _php(item)) for key, item in value.items()]
    if isinstance(value, list):
        return [(index, _php(item)) for index, item in enumerate(value)]
    return value


def _float(value):
    if value == 0.0:
        return "-0.0" if math.copysign(1.0, value) < 0 else "0.0"
    text = repr(value)
    if "e" in text:
        mantissa, exponent = text.split("e")
        if "." not in mantissa:
            mantissa += ".0"
        sign = "-" if exponent.startswith("-") else "+"
        return f"{mantissa}e{sign}{exponent.lstrip('+-').lstrip('0') or '0'}"
    return text if "." in text else text + ".0"


def _encode(value, out):
    if value is None:
        out.append("null")
    elif isinstance(value, bool):
        out.append("true" if value else "false")
    elif isinstance(value, int):
        out.append(str(value))
    elif isinstance(value, float):
        out.append(_float(value))
    elif isinstance(value, str):
        out.append(json.dumps(value, ensure_ascii=True))
    elif all(key == index for index, (key, _) in enumerate(value)):
        out.append("[")
        for index, (_, item) in enumerate(value):
            out.append("," if index else "")
            _encode(item, out)
        out.append("]")
    else:
        out.append("{")
        for index, (key, item) in enumerate(sorted(value, key=lambda pair: str(pair[0]))):
            out.append("," if index else "")
            out.append(json.dumps(str(key), ensure_ascii=True) + ":")
            _encode(item, out)
        out.append("}")


def verify(raw):
    """Return the recomputed checksum of an export whose recorded one matches, else raise."""
    bundle = json.loads(raw)
    integrity = bundle.pop("integrity", None)
    if not isinstance(integrity, dict) or integrity.get("canonicalization") != "json-recursive-ksort-v1" \
            or integrity.get("checksum_algorithm") != "sha256":
        raise ValueError("export has no json-recursive-ksort-v1 sha256 integrity block")
    out = []
    _encode(_php(bundle), out)
    checksum = hashlib.sha256("".join(out).encode()).hexdigest()
    if integrity.get("checksum") != checksum:
        raise ValueError("recorded v2 checksum does not match the export")
    return checksum
