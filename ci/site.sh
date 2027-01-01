#!/bin/sh
# Puts the project's site (GitHub Pages) together from its parts. A deployment
# replaces the whole site, so every part has to be in it each time.
#   site.sh <new folder> <the documentation's folder> [<the chart repository's folder>]
# The parts: the start page (site/) and the Helm chart repository, both at the
# root (the charts' address is in users' Helm set-ups: it can't move), and the
# documentation (`ci/docs.py build`) in docs/. Another part goes into a folder
# of its own: `part <its files> <folder>`.
set -eu
to=$1 docs=$2 charts=${3:-}
root=$(cd "$(dirname "$0")/.." && pwd)
mkdir "$to"

# Copies a part's files into a folder of the site; two parts never share a file.
part() {
  from=$1 into=$to${2:+/$2}
  mkdir -p "$into"
  for file in "$from"/*; do
    name=${file##*/}
    if [ -e "$into/$name" ]; then
      echo "two parts of the site have ${2:+$2/}$name" >&2
      exit 1
    fi
    cp -R "$file" "$into/"
  done
}

part "$root/site"
cp "$root/flwrs-logo.svg" "$to/"
part "$docs" docs
if [ -n "$charts" ]; then part "$charts"; fi
