python3 - <<'PY'
import pathlib
want = b"200 3\n301 1\n404 2\n500 1\n"
p = pathlib.Path("summary.txt")
got = p.read_bytes() if p.exists() else b""
raise SystemExit(0 if got == want else 1)
PY
