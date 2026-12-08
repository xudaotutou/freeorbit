#!/bin/sh
# Offline tests: the kernel against stock wasmtime, and the full loop against a scripted
# model. No network, no model API, no container needed.
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
KERNEL=${ORBIT_KERNEL:-$ROOT/dist/orbit-kernel.wasm}
WASMTIME=${ORBIT_WASMTIME:-wasmtime}
ORBIT=$ROOT/driver/orbit
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
fails=0

ok()   { printf 'ok   %s\n' "$1"; }
bad()  { printf 'FAIL %s\n' "$1"; fails=$((fails + 1)); }
check() { # name, expected, actual
  if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi
}
k() { "$WASMTIME" run "$KERNEL" "$@"; }

step() { k step "$1"; }

[ -f "$KERNEL" ] || { echo "kernel missing: $KERNEL (run make kernel)"; exit 1; }

# ---- the kernel is only allowed standard WASI ---------------------------------------
if command -v wasm-tools >/dev/null 2>&1; then
  mods=$(wasm-tools print "$KERNEL" | sed -n 's/.*(import "\([^"]*\)".*/\1/p' | sort -u | tr '\n' ' ')
  check "imports are standard WASI only" "wasi_snapshot_preview1 " "$mods"
fi

# ---- prompt and version --------------------------------------------------------------
prompt=$(k prompt)
case $prompt in
  *'"action":"exec"'*) ok "prompt states the wire protocol" ;;
  *) bad "prompt does not state the wire protocol" ;;
esac
case $(k version) in
  *wasi-preview1*) ok "version names the runtime contract" ;;
  *) bad "version line unexpected" ;;
esac

# ---- typed action compilation --------------------------------------------------------
out=$(step '{"ctx_tokens":100,"ctx_limit":1000,"reply":"{\"action\":\"exec\",\"shell\":\"ls -la\",\"timeout_s\":30}"}')
check "exec compiles" "exec" "$(printf '%s' "$out" | jq -r .action)"
check "exec keeps timeout" "30" "$(printf '%s' "$out" | jq -r .timeout_s)"
check "exec has no memory hint when context is small" "null" "$(printf '%s' "$out" | jq -r '.memory // null')"

out=$(step '{"ctx_tokens":950,"ctx_limit":1000,"reply":"{\"action\":\"exec\",\"shell\":\"echo hi\"}"}')
check "memory pressure adds a keep hint" "12" "$(printf '%s' "$out" | jq -r .memory.keep)"
check "missing timeout defaults" "120" "$(printf '%s' "$out" | jq -r .timeout_s)"

out=$(step '{"ctx_tokens":1,"ctx_limit":10,"reply":"{\"action\":\"exec\",\"shell\":\"x\",\"timeout_s\":999999}"}')
check "timeout is clamped to the maximum" "86400" "$(printf '%s' "$out" | jq -r .timeout_s)"

out=$(step '{"ctx_tokens":1,"ctx_limit":10,"reply":"Sure, I will run ls now."}')
check "prose reply is rejected, not guessed at" "retry" "$(printf '%s' "$out" | jq -r .action)"
check "rejection is typed" "not-json" "$(printf '%s' "$out" | jq -r .reason | cut -d: -f1)"

out=$(step '{"ctx_tokens":1,"ctx_limit":10,"reply":"{\"action\":\"exec\",\"shell\":\"\"}"}')
check "empty shell is rejected" "empty-shell" "$(printf '%s' "$out" | jq -r .reason | cut -d: -f1)"

out=$(step '{"ctx_tokens":1,"ctx_limit":10,"reply":"{\"action\":\"exec\"}"}')
check "missing shell is rejected" "missing-shell" "$(printf '%s' "$out" | jq -r .reason | cut -d: -f1)"

out=$(step '{"ctx_tokens":1,"ctx_limit":10,"reply":"{\"action\":\"done\",\"summary\":\"finished\"}"}')
check "done compiles" "done" "$(printf '%s' "$out" | jq -r .action)"

# ---- the full loop against a scripted model ------------------------------------------
work=$TMP/work && mkdir -p "$work"
mock=$TMP/mock.txt
cat > "$mock" <<'MOCK'
{"action":"exec","shell":"printf 'hello from the kernel\n' > out.txt","timeout_s":10}
{"action":"exec","shell":"cat out.txt","timeout_s":5}
{"action":"done","summary":"wrote out.txt with a greeting"}
MOCK
( cd "$work" && ORBIT_MOCK="$mock" ORBIT_HOME="$work/.orbit" "$ORBIT" run "write a greeting" \
    > "$TMP/stdout" 2> "$TMP/stderr" )
check "loop wrote the file the model asked for" "hello from the kernel" "$(cat "$work/out.txt")"
check "loop reports the summary on stdout" "wrote out.txt with a greeting" "$(cat "$TMP/stdout")"
check "loop recorded the turn count" "3" "$(jq -r .turns "$work/.orbit/log/result.json")"
check "tool output was recorded" "6" "$(jq -r 'length' "$work/.orbit/transcript.json")"

# ---- a rejected step is fed back, and the loop recovers ------------------------------
work2=$TMP/work2 && mkdir -p "$work2"
mock2=$TMP/mock2.txt
cat > "$mock2" <<'MOCK'
I think I should look at the files first.
{"action":"exec","shell":"printf recovered > r.txt","timeout_s":5}
{"action":"done","summary":"recovered after a rejected step"}
MOCK
( cd "$work2" && ORBIT_MOCK="$mock2" ORBIT_HOME="$work2/.orbit" "$ORBIT" run "recover" \
    > /dev/null 2> "$TMP/stderr2" )
check "the model's prose reply was fed back as a typed rejection" \
  "yes" "$(jq -r '[.[] | select(.content | test("the step was rejected"))] | length > 0 | if . then "yes" else "no" end' "$work2/.orbit/transcript.json")"
check "the loop recovered after the rejection" "recovered" "$(cat "$work2/r.txt")"

# ---- a budget stop is reported, not silently swallowed -------------------------------
work3=$TMP/work3 && mkdir -p "$work3"
printf '{"action":"exec","shell":"true","timeout_s":1}\n' > "$TMP/mock3.txt"
for i in 1 2 3 4; do printf '{"action":"exec","shell":"true","timeout_s":1}\n' >> "$TMP/mock3.txt"; done
set +e
( cd "$work3" && ORBIT_MOCK="$TMP/mock3.txt" ORBIT_HOME="$work3/.orbit" ORBIT_MAX_TURNS=2 \
    "$ORBIT" run "never ends" > /dev/null 2>&1 )
rc=$?
set -e
check "exhausting the turn budget is a failure exit" "1" "$rc"

printf '\n%s\n' "----------------------------------------"
if [ "$fails" -eq 0 ]; then
  echo "all checks passed"
else
  echo "$fails check(s) failed"
  exit 1
fi
