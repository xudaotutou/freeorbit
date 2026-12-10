python3 - <<'PY'
import pathlib
want = ["200 3", "301 1", "404 2", "500 1"]
p = pathlib.Path("summary.txt")
if not p.exists():
    raise SystemExit(1)
got = [line.strip() for line in p.read_text(errors="replace").splitlines() if line.strip()]
raise SystemExit(0 if got == want else 1)
PY
