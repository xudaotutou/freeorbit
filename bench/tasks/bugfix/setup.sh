cat > sum.py <<'PY'
def total(values):
    # BUG: starts at the first value instead of 0, so an empty list crashes
    result = values[0]
    for v in values[1:]:
        result += v
    return result
PY
cat > test_sum.py <<'PY'
from sum import total
assert total([1, 2, 3]) == 6
assert total([]) == 0
assert total([-1, 1]) == 0
print("ok")
PY
