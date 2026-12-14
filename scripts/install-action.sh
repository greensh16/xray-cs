#!/usr/bin/env bash

set -euo pipefail
VERSION="$INPUT_XRAY_VERSION"

if [[ "$VERSION" == "latest" ]]; then
  VERSION=$(curl -sSfL \
    https://api.github.com/repos/greensh16/xray-cs/releases/latest \
    | python3 -c 'import json, sys; print(json.load(sys.stdin)["tag_name"])')
fi

# Asset names must match .github/workflows/release.yml.
OS=$(uname -s)
ARCH=$(uname -m)
case "${OS}-${ARCH}" in
  Linux-x86_64)             ASSET="xray-linux-x86_64" ;;
  Linux-aarch64|Linux-arm64) ASSET="xray-linux-aarch64" ;;
  Darwin-arm64)            ASSET="xray-macos-arm64" ;;
  *)
    echo "::error::Unsupported runner platform: ${OS} ${ARCH}"
    exit 1 ;;
esac

URL="https://github.com/greensh16/xray-cs/releases/download/${VERSION}/${ASSET}"
echo "Downloading xray ${VERSION} from ${URL}"
INSTALL_DIR=$(mktemp -d "${RUNNER_TEMP}/xray.XXXXXXXX")
curl -sSfL "$URL" -o "$INSTALL_DIR/xray"
chmod +x "$INSTALL_DIR/xray"
"$INSTALL_DIR/xray" --version
echo "$INSTALL_DIR" >> "$GITHUB_PATH"
