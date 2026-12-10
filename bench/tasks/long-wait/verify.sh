python3 - <<'PY'
import pathlib
r = pathlib.Path("result.txt")
ok = r.exists() and r.read_text(errors="replace").strip() == "built"
art = pathlib.Path("dist/artifact.txt")
ok = ok and art.exists() and "BUILD DONE" in art.read_text(errors="replace")
raise SystemExit(0 if ok else 1)
PY
