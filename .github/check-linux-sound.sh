#!/usr/bin/env bash
# Runs `sound_check` (the first argument) on a Linux machine without a sound
# card or desktop, like CI's: a private PipeWire with a pretended speaker.
set -euo pipefail
check=$(realpath "$1")
XDG_RUNTIME_DIR=$(mktemp -d)
export XDG_RUNTIME_DIR check
exec dbus-run-session -- bash -euo pipefail -c '
    trap "kill \$(jobs -p) 2> /dev/null || true" EXIT
    pipewire & sleep 1
    wireplumber 2> "$XDG_RUNTIME_DIR/wireplumber.log" & sleep 2
    pw-cli create-node adapter "{
        factory.name = support.null-audio-sink, node.name = speaker, media.class = Audio/Sink,
        object.linger = true, audio.position = [ FL FR ] }"
    sleep 1
    "$check" play 440 20 & sleep 2
    pw-link --links
    RUST_LOG=info "$check" check 440
'
