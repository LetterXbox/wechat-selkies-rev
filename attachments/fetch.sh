#!/bin/sh
set -eu
revision=3804ae249f1dbe9ee7990a25ae6e37fb0927df70
digest=a65d130d2d432e0a2fa97c1cb7c7f4749b2f9bacd367b91709f0081a667d6e5e
mkdir -p "$1"
cd "$1"
curl --retry 3 -fsSL "https://codeload.github.com/selkies-project/selkies/tar.gz/$revision" -o selkies.tar.gz
echo "$digest  selkies.tar.gz" | sha256sum -c -
tar -xzf selkies.tar.gz --strip-components=1
rm selkies.tar.gz
