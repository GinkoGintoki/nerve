#!/bin/sh
# What building and smoke-testing Nerve on an Ubuntu CI machine needs.
set -eu
. /etc/os-release
wget -qO- https://apt.llvm.org/llvm-snapshot.gpg.key |
    sudo gpg --dearmor --yes -o /usr/share/keyrings/llvm.gpg
echo "deb [signed-by=/usr/share/keyrings/llvm.gpg] https://apt.llvm.org/$VERSION_CODENAME/ llvm-toolchain-$VERSION_CODENAME-21 main" |
    sudo tee /etc/apt/sources.list.d/llvm.list > /dev/null
sudo apt-get update -q
# GPUI; voice (sound, push-to-talk keys, GIO for screen capture, and the C++
# compiler libwebrtc asks for); recording the computer's sound (PipeWire, and
# libclang to read its headers; the rest of PipeWire to check it); a software
# GPU and virtual screen for the smoke test.
sudo apt-get install -yq \
    pkg-config libxkbcommon-dev libxkbcommon-x11-dev libwayland-dev libx11-xcb-dev \
    libxcb1-dev libfontconfig-dev libfreetype-dev \
    libasound2-dev libx11-dev libglib2.0-dev clang-21 \
    libpipewire-0.3-dev libclang1-21 pipewire pipewire-alsa pipewire-bin wireplumber dbus \
    libvulkan1 mesa-vulkan-drivers xvfb imagemagick xdotool
echo "CC=clang-21" >> "$GITHUB_ENV"
echo "CXX=clang++-21" >> "$GITHUB_ENV"
