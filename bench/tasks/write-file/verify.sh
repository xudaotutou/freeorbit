python3 - <<'PY'
import pathlib
want = b"hello freeorbit\n"
got = pathlib.Path("greeting.txt").read_bytes() if pathlib.Path("greeting.txt").exists() else b""
raise SystemExit(0 if got == want else 1)
PY
