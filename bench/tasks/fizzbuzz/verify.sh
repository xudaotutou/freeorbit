python3 - <<'PY'
import pathlib, subprocess, sys
p = pathlib.Path("fizzbuzz.py")
if not p.exists():
    raise SystemExit(1)
want = [str(i) if not (i % 3 == 0 or i % 5 == 0) else ("FizzBuzz" if i % 15 == 0 else ("Fizz" if i % 3 == 0 else "Buzz")) for i in range(1, 16)]
out = subprocess.run([sys.executable, "fizzbuzz.py"], capture_output=True, text=True).stdout
got = [line.strip() for line in out.splitlines() if line.strip()]
raise SystemExit(0 if got == want else 1)
PY
