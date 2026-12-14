#!/usr/bin/env bash

set -euo pipefail

FORMAT="$INPUT_FORMAT"
MIN_SEV="$INPUT_MIN_SEVERITY"
FAIL_ON="$INPUT_FAIL_ON"
ARGS=(--min-severity "$MIN_SEV")
if [[ -n "$INPUT_CONFIG" ]]; then
  ARGS+=(--config "$INPUT_CONFIG")
fi

# Start with the flag separator so this array is never empty. Bash 3.2
# treats an empty array expansion under nounset as an unbound variable.
PATH_ARGS=(--)
PATH_INPUT=${INPUT_PATHS//$'\n'/ }
if [[ -n "${PATH_INPUT//[[:space:]]/}" ]]; then
  read -r -a INPUT_PATH_ARGS <<< "$PATH_INPUT"
  PATH_ARGS+=("${INPUT_PATH_ARGS[@]}")
fi

SARIF_FILE="${GITHUB_WORKSPACE}/xray-results.sarif"

# Count diagnostics from the JSON envelope so `issues-found` is a real total
# rather than a 0/1 flag derived from the exit code.
COUNT_JSON=$(xray --format json --fail-on never "${ARGS[@]}" "${PATH_ARGS[@]}" || true)
ISSUES=$(printf '%s' "$COUNT_JSON" | python3 -c \
  'import json,sys; print(json.load(sys.stdin)["summary"]["total"])' 2>/dev/null || echo 0)
echo "issues-found=${ISSUES}" >> "$GITHUB_OUTPUT"

# xray applies the severity gate itself, so every documented value of fail-on
# (hint | warning | error | never) is honoured.
CMD=(xray --format "$FORMAT" --fail-on "$FAIL_ON" "${ARGS[@]}" "${PATH_ARGS[@]}")

EXIT_CODE=0
if [[ "$FORMAT" == "sarif" ]]; then
  "${CMD[@]}" > "$SARIF_FILE" || EXIT_CODE=$?
  echo "sarif-file=${SARIF_FILE}" >> "$GITHUB_OUTPUT"
else
  "${CMD[@]}" || EXIT_CODE=$?
fi

# Exit code 2 is an internal error and always fails the step.
exit $EXIT_CODE
