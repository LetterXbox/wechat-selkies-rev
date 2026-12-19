#!/bin/sh
set -eu
revision=f3941b2c0141ec8421a913a960a75988da237ce5
digest=9fd44ec2b6a62b161fc7f267427217d5d3b67f5e2cfc4630c4cf3603b8610ecf
mkdir -p "$1"
cd "$1"
curl --retry 3 -fsSL "https://codeload.github.com/selkies-project/selkies/tar.gz/$revision" -o selkies.tar.gz
echo "$digest  selkies.tar.gz" | sha256sum -c -
tar -xzf selkies.tar.gz --strip-components=1
rm selkies.tar.gz
