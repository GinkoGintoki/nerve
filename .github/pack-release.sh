#!/usr/bin/env bash
# pack-release.sh <version> <built> <release> <sign-release>: from what ci.yml
# built, for whichever systems it did, to the files of a release, and notes.md
# that tells them apart.
set -euo pipefail

version=$1 built=$2 release=$3 sign=$4
mkdir -p "$release"
programs=()
printf '| | App | Server |\n|---|---|---|\n' > notes.md
for system in windows-x64 linux-x64 macos-arm64; do
  app=$built/nerve-app-$system server=$built/nerve-server-$system
  [ -d "$app" ] || continue
  if [ "$system" = windows-x64 ]; then
    name=Windows end=.exe program=$app/nerve.exe
    cp "$app/nerve.exe" "$release/nerve-$system$end"
    cp "$server/nerve-server.exe" "$release/nerve-server-$system$end"
  else
    name=Linux end=.tar.gz program=$built/$system/nerve
    [ "$system" = linux-x64 ] || name="macOS (Apple Silicon)"
    mkdir "$built/$system"
    tar xzf "$app/nerve-$system$end" -C "$built/$system"
    cp "$app/nerve-$system$end" "$server/nerve-server-$system$end" "$release/"
  fi
  programs+=("$system=$program")
  echo "| $name | \`nerve-$system$end\` | \`nerve-server-$system$end\` |" >> notes.md
done
printf '\nThe other files are for servers that hand out updates.\n' >> notes.md
# For the server to hand out.
"$sign" pack "$version" "$release" "${programs[@]}"
ls -l "$release"
