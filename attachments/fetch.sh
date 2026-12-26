#!/bin/sh
set -eu
revision=5a867245cc9954a51fd6c00086c67ef57cbf3464
digest=dadb19f193be9786266a35911778dd3724dc62f074256016ffacf4100b653486
mkdir -p "$1"
cd "$1"
curl --retry 3 -fsSL "https://codeload.github.com/selkies-project/selkies/tar.gz/$revision" -o selkies.tar.gz
echo "$digest  selkies.tar.gz" | sha256sum -c -
tar -xzf selkies.tar.gz --strip-components=1
rm selkies.tar.gz
