#!/usr/bin/env bash
# next-version.sh <wanted> <latest>: the version to release. `wanted` may be
# empty for the one after `latest`, which is empty before the first release.
set -euo pipefail

wanted=${1#v} latest=${2#v}
number='(0|[1-9][0-9]*)'
three="$number\.$number\.$number"

if [ -z "$wanted" ]; then
  if [ -z "$latest" ]; then
    wanted=0.2.0
  else
    [[ $latest =~ ^$three$ ]] || { echo "the latest is $latest: say which comes next" >&2; exit 1; }
    wanted=${BASH_REMATCH[1]}.${BASH_REMATCH[2]}.$((BASH_REMATCH[3] + 1))
  fi
fi
if ! [[ $wanted =~ ^$three(-[a-z]+\.$number)?$ ]]; then
  echo "\"$wanted\" isn't a version like 0.2.0 or 0.2.0-test.1" >&2; exit 1
fi
# Apps only ever go up, so one that is older would reach nobody.
if [ -n "$latest" ]; then
  highest=$(printf '%s\n' "${wanted%%-*}" "$latest" | sort -V | tail -1)
  if [ "$highest" != "${wanted%%-*}" ] || [ "${wanted%%-*}" = "$latest" ]; then
    echo "$wanted isn't newer than $latest" >&2; exit 1
  fi
fi
echo "$wanted"
