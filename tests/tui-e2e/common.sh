# Both suites set SHOT to the workflow's uploaded screenshots directory.
run_tui_test() { tui-test --failure-artifacts "$SHOT" "$@"; }

expect_within() {
  local deadline=$((SECONDS + $1))
  shift
  until tt "$@" --timeout 0 --failure-artifact-mode none >/dev/null 2>&1; do
    if (( SECONDS >= deadline )); then
      tt "$@" --timeout 0
      return
    fi
    sleep 0.25
  done
}
