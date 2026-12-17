#!/bin/sh
set -eu
platform=$1
version=$2
case "$platform" in
  freebsd_amd64|openbsd_amd64)
    CARGO_TARGET_DIR=$(mktemp -d /var/tmp/rfrp.XXXXXXXX)
    export CARGO_TARGET_DIR
    export CARGO_BUILD_JOBS=2
    exec python3 -B packaging/release.py build "$platform"
    ;;
  freebsd_arm64|openbsd_arm64)
    case "$(uname -m)" in arm64|aarch64) ;; *) exit 1 ;; esac
    name="rfrp_${version}_$platform"
    work=$(mktemp -d /var/tmp/rfrp.XXXXXXXX)
    tar -xzf "dist/$name.tar.gz" -C "$work" "$name/rfrpc" "$name/rfrps"
    for role in rfrpc rfrps; do
      result=$("$work/$name/$role" --version)
      echo "$result"
      case "$result " in "$role $version "*) ;; *) exit 1 ;; esac
    done
    ;;
  *) exit 1 ;;
esac
