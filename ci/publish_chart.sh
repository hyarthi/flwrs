#!/bin/sh
# Adds the Helm chart to a chart repository's folder: its package, index.yaml,
# Artifact Hub's file and a start page.
#   publish_chart.sh <folder> <the repository's address>
# A version that's there already is never changed: the same content is left
# alone, other content is an error (raise the chart's version).
set -eu
to=$(cd "$1" && pwd) url=$2
root=$(cd "$(dirname "$0")/.." && pwd)
chart=$root/deploy/helm/flwrs
version=$(sed -n 's/^version: *//p' "$chart/Chart.yaml")
new=$(mktemp -d)
trap 'rm -rf "$new"' EXIT
helm package "$chart" --destination "$new" >/dev/null
package=flwrs-$version.tgz
if [ -f "$to/$package" ]; then
  mkdir "$new/a" "$new/b"
  tar -xzf "$to/$package" -C "$new/a"
  tar -xzf "$new/$package" -C "$new/b"
  if diff -r "$new/a" "$new/b" >&2; then
    echo "chart $version is published already"
  else
    echo "chart $version is published with other content: raise version in Chart.yaml" >&2
    exit 1
  fi
else
  mkdir "$new/add"
  mv "$new/$package" "$new/add/"
  if [ -f "$to/index.yaml" ]; then
    helm repo index "$new/add" --url "$url" --merge "$to/index.yaml"
  else
    helm repo index "$new/add" --url "$url"
  fi
  cp "$new/add/$package" "$new/add/index.yaml" "$to/"
  echo "added chart $version"
fi
cp "$root/deploy/helm/artifacthub-repo.yml" "$to/"
touch "$to/.nojekyll"
cat >"$to/index.html" <<HTML
<!doctype html>
<html lang="en">
<meta charset="utf-8">
<meta name="viewport" content="width=device-width">
<title>flwrs Helm charts</title>
<style>body { font: 16px/1.5 system-ui, sans-serif; max-width: 44rem; margin: 3rem auto; padding: 0 1rem; color-scheme: light dark }</style>
<h1>flwrs Helm charts</h1>
<pre>helm repo add flwrs $url
helm install flwrs flwrs/flwrs</pre>
<p><a href="https://github.com/hyarthi/flwrs/blob/main/deploy/helm/flwrs/README.md">The chart</a> · <a href="https://github.com/hyarthi/flwrs">flwrs</a></p>
</html>
HTML
