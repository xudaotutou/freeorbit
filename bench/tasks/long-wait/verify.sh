python3 - <<'PY'
import pathlib
ok = pathlib.Path("result.txt").read_bytes() == b"built\n" if pathlib.Path("result.txt").exists() else False
art = pathlib.Path("dist/artifact.txt")
ok = ok and art.exists() and b"BUILD DONE" in art.read_bytes()
raise SystemExit(0 if ok else 1)
PY
