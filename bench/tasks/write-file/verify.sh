python3 - <<'PY'
import pathlib
p = pathlib.Path("greeting.txt")
ok = p.exists() and p.read_text(errors="replace").strip() == "hello freeorbit"
raise SystemExit(0 if ok else 1)
PY
