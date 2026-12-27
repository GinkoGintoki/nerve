#!/usr/bin/env bash
# Tests next-version.sh: what is wanted, the latest release, what comes out.
cd "$(dirname "$0")"
failed=0
check() {
  got=$(bash ./next-version.sh "$1" "$2" 2> /dev/null || echo refused)
  if [ "$got" != "$3" ]; then
    echo "\"$1\" after \"$2\": $got instead of $3"; failed=1
  fi
}
check "" "" 0.2.0
check "" v0.2.0 0.2.1
check "" v0.2.9 0.2.10
check 0.3.0 v0.2.10 0.3.0
check v0.3.0 v0.2.0 0.3.0
check v0.3.0-test.1 v0.2.0 0.3.0-test.1
check 0.2.0 v0.2.0 refused
check 0.1.9 v0.2.0 refused
check 0.2.9 v0.2.10 refused
check 1.0 "" refused
check 01.2.3 "" refused
check "0.2.0; rm" "" refused
exit $failed
