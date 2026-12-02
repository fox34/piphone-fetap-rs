# Development container for piphone.
#
# Debian Trixie, like Raspberry Pi OS, so the system libraries match the ones
# the phone links against. The hardware itself is not available in here: the
# GPIO and ALSA code builds and its tests run, but nothing drives a real pin or
# sound card. Release builds belong on the Raspberry Pi 5 (see AGENTS.md).
FROM mcr.microsoft.com/devcontainers/rust:1-trixie

# The native libraries the Linux-only dependencies need (`alsa`, `gpiod`), the
# same list as in README.md, plus the ALSA utilities for poking at audio.
RUN apt-get update \
    && export DEBIAN_FRONTEND=noninteractive \
    && apt-get install -y --no-install-recommends \
        build-essential \
        pkg-config \
        libasound2-dev \
        libgpiod-dev \
        alsa-utils \
    && apt-get clean \
    && rm -rf /var/lib/apt/lists/*
