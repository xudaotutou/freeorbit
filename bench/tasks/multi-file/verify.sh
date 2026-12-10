python3 - <<'PY'
import pathlib
want = b"1\n2\n3\n"
p = pathlib.Path("out.txt")
got = p.read_bytes() if p.exists() else b""
raise SystemExit(0 if got == want else 1)
PY
