# Builds the package for arm64 on an amd64 machine, and for amd64.
FROM rust:trixie
RUN dpkg --add-architecture arm64 && apt-get update -q \
 && apt-get install -qy --no-install-recommends debhelper crossbuild-essential-arm64 pkgconf \
    libasound2-dev libasound2-dev:arm64 lintian fakeroot lld \
 && rm -rf /var/lib/apt/lists/* && rustup target add aarch64-unknown-linux-gnu
