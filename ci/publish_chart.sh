#!/bin/sh
# Adds the Helm charts to a chart repository's folder: their packages,
# index.yaml and Artifact Hub's file.
#   publish_chart.sh <folder> <the repository's address>
# A version that's there already is never changed: the same content is left
# alone, other content is an error (raise the chart's version).
set -eu
to=$(cd "$1" && pwd) url=$2
root=$(cd "$(dirname "$0")/.." && pwd)
new=$(mktemp -d)
trap 'rm -rf "$new"' EXIT
mkdir "$new/add"
for name in flwrs flwrs-operator; do
  chart=$root/deploy/helm/$name
  version=$(sed -n 's/^version: *//p' "$chart/Chart.yaml")
  package=$name-$version.tgz
  helm package "$chart" --destination "$new" >/dev/null
  if [ -f "$to/$package" ]; then
    mkdir -p "$new/a" "$new/b"
    tar -xzf "$to/$package" -C "$new/a"
    tar -xzf "$new/$package" -C "$new/b"
    if diff -r "$new/a/$name" "$new/b/$name" >&2; then
      echo "chart $name $version is published already"
    else
      echo "chart $name $version is published with other content: raise version in its Chart.yaml" >&2
      exit 1
    fi
  else
    mv "$new/$package" "$new/add/"
    echo "adding chart $name $version"
  fi
done
if [ -n "$(ls "$new/add")" ]; then
  if [ -f "$to/index.yaml" ]; then
    helm repo index "$new/add" --url "$url" --merge "$to/index.yaml"
  else
    helm repo index "$new/add" --url "$url"
  fi
  cp "$new"/add/* "$to/"
fi
cp "$root/deploy/helm/artifacthub-repo.yml" "$to/"
