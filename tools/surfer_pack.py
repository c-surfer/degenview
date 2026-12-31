#!/usr/bin/env python3
"""Pack the Surfer RSI sources into the files the app ships.

    tools/surfer_pack.py [--master PATH] [--trial PATH]

The master script is split at its `// === FREE ===` and `// === PRO ===` marker lines:
the markers are removed, the FREE part is written as `src/model/pine/bundled/surfer-rsi.pine`
and the PRO part is encrypted with the HMAC-SHA256 CTR stream used by
`src/service/surfer/crypto.rs` into `src/service/surfer/surfer_pro.bin`.  The key is read from
`DEFAULT_PRO_KEY` in `crypto.rs`; it is never written to disk or printed.

The trial script is copied byte for byte to `src/model/pine/bundled/surfer-rsi-trial.pine`
after checking that it declares the `[s]RSI(t)` indicator (the current source spells the
title `[s]RSI (t)`, with a space, so both spellings are accepted).

Standard library only.  Print the SHA-256 and size of each written file, not their contents.
"""

import argparse
import ast
import hashlib
import hmac
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_MASTER = Path(
    "/home/jeff/.gemini/antigravity-ide/scratch/Projects/indicators/surfer-rsi/"
    "surfer-rsi.master.pine"
)
DEFAULT_TRIAL = Path(
    "/home/jeff/.gemini/antigravity-ide/scratch/Projects/indicators/surfer-rsi/"
    "surfer-rsi-trial.pine"
)

CRYPTO_RS = ROOT / "src/service/surfer/crypto.rs"
FREE_OUT = ROOT / "src/model/pine/bundled/surfer-rsi.pine"
PRO_OUT = ROOT / "src/service/surfer/surfer_pro.bin"
TRIAL_OUT = ROOT / "src/model/pine/bundled/surfer-rsi-trial.pine"

FREE_MARKER = "// === FREE ==="
PRO_MARKER = "// === PRO ==="
FREE_HEADER = "//@version"
PRO_HEADER = "// [Surfer] PRO Extension"
# The trial source currently declares `[s]RSI (t)`; `[s]RSI(t)` is accepted too.
TRIAL_DECLARATION = re.compile(rb"indicator\('\[s\]RSI ?\(t\)'")


class PackError(Exception):
    pass


def section_of(master: str) -> tuple[str, str]:
    """Split the master at the FREE/PRO markers, without the marker lines."""
    lines = master.splitlines(keepends=True)
    free_marks = [i for i, line in enumerate(lines) if line.rstrip("\r\n").strip() == FREE_MARKER]
    pro_marks = [i for i, line in enumerate(lines) if line.rstrip("\r\n").strip() == PRO_MARKER]
    if len(free_marks) != 1:
        raise PackError(f"master must contain exactly one {FREE_MARKER!r} line")
    if len(pro_marks) != 1:
        raise PackError(f"master must contain exactly one {PRO_MARKER!r} line")
    free_at, pro_at = free_marks[0], pro_marks[0]
    if free_at >= pro_at:
        raise PackError(f"{FREE_MARKER!r} must come before {PRO_MARKER!r}")
    free = "".join(lines[free_at + 1 : pro_at])
    pro = "".join(lines[pro_at + 1 :])
    if not free.startswith(FREE_HEADER):
        raise PackError(f"the FREE section must start with {FREE_HEADER!r}")
    if not pro.startswith(PRO_HEADER):
        raise PackError(f"the PRO section must start with {PRO_HEADER!r}")
    # The shipped FREE file has a single terminating newline.
    free = free.rstrip("\r\n") + "\n"
    if pro.strip() and not pro.endswith("\n"):
        pro += "\n"
    return free, pro


def read_pro_key(crypto_rs: Path) -> bytes:
    """Read DEFAULT_PRO_KEY from crypto.rs without ever exposing it."""
    source = crypto_rs.read_text(encoding="utf-8")
    match = re.search(
        r'pub\s+const\s+DEFAULT_PRO_KEY\s*:\s*&str\s*=\s*("(?:[^"\\]|\\.)*")\s*;',
        source,
    )
    if not match:
        raise PackError(f"DEFAULT_PRO_KEY not found in {crypto_rs}")
    try:
        key = ast.literal_eval(match.group(1))
    except (SyntaxError, ValueError) as error:
        raise PackError("DEFAULT_PRO_KEY is not a readable string literal") from error
    if not isinstance(key, str) or not key:
        raise PackError("DEFAULT_PRO_KEY is empty")
    return key.encode("utf-8")


def crypt_ctr(key: bytes, data: bytes) -> bytes:
    """HMAC-SHA256(key, counter u64 big-endian) keystream XORed over 32-byte chunks."""
    out = bytearray(len(data))
    for counter, offset in enumerate(range(0, len(data), 32)):
        keystream = hmac.new(key, counter.to_bytes(8, "big"), hashlib.sha256).digest()
        chunk = data[offset : offset + 32]
        out[offset : offset + len(chunk)] = bytes(b ^ k for b, k in zip(chunk, keystream))
    return bytes(out)


def write_with_report(path: Path, data: bytes, label: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(data)
    digest = hashlib.sha256(data).hexdigest()
    try:
        shown = path.relative_to(ROOT)
    except ValueError:
        shown = path
    print(f"{label}: {shown} {len(data)} bytes sha256={digest}")


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--master", type=Path, default=DEFAULT_MASTER, help="master FREE/PRO .pine")
    parser.add_argument("--trial", type=Path, default=DEFAULT_TRIAL, help="trial .pine to copy")
    parser.add_argument("--crypto", type=Path, default=CRYPTO_RS, help="crypto.rs with DEFAULT_PRO_KEY")
    parser.add_argument("--free-out", type=Path, default=FREE_OUT)
    parser.add_argument("--pro-out", type=Path, default=PRO_OUT)
    parser.add_argument("--trial-out", type=Path, default=TRIAL_OUT)
    options = parser.parse_args(argv)

    try:
        free, pro = section_of(options.master.read_text(encoding="utf-8"))
        trial = options.trial.read_bytes()
        if not TRIAL_DECLARATION.search(trial):
            raise PackError(
                "trial script must declare indicator('[s]RSI(t)' or '[s]RSI (t)'"
            )
        key = read_pro_key(options.crypto)
        free_bytes = free.encode("utf-8")
        pro_bytes = pro.encode("utf-8")
        encrypted = crypt_ctr(key, pro_bytes)
        if crypt_ctr(key, encrypted) != pro_bytes:
            raise PackError("PRO payload failed its encryption round-trip check")
    except (OSError, UnicodeError, PackError) as error:
        print(f"surfer_pack: error: {error}", file=sys.stderr)
        return 1

    write_with_report(options.free_out, free_bytes, "FREE")
    write_with_report(options.pro_out, encrypted, "PRO")
    write_with_report(options.trial_out, trial, "TRIAL")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
