python3 - <<'PY'
import pathlib
p = pathlib.Path("out.txt")
if not p.exists():
    raise SystemExit(1)
got = [line.strip() for line in p.read_text(errors="replace").splitlines() if line.strip()]
raise SystemExit(0 if got == ["1", "2", "3"] else 1)
PY
