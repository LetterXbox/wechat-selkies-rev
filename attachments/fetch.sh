#!/bin/sh
set -eu
revision=ac3d326b3f6ab9c712eacf495a9385ba90141afb
digest=773fa7ddb9dbd92f1d6278c76761bbd35240c49b30641dd69690dc8a854581c6
mkdir -p "$1"
cd "$1"
curl --retry 3 -fsSL "https://codeload.github.com/selkies-project/selkies/tar.gz/$revision" -o selkies.tar.gz
echo "$digest  selkies.tar.gz" | sha256sum -c -
tar -xzf selkies.tar.gz --strip-components=1
rm selkies.tar.gz
