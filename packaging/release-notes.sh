#!/bin/sh
# Print the release notes for one version from CHANGELOG.md: the text of its
# "## [VERSION] - DATE" section, without the heading. Fails if the section
# is missing or empty, so a release can't go out without notes.
#
# Usage: packaging/release-notes.sh VERSION [CHANGELOG]
#   VERSION    e.g. 0.4.0 (without the "v")
#   CHANGELOG  defaults to CHANGELOG.md
set -eu

version=$1
file=${2:-CHANGELOG.md}

notes=$(awk -v heading="## [$version]" '
  index($0, heading) == 1 { found = 1; next }
  found && /^## \[/ { exit }
  # The link list at the end belongs to no section.
  found && /^\[[^]]*\]: / { exit }
  found { print }
' "$file")

# Drop blank lines at the start and the end.
notes=$(printf '%s\n' "$notes" | sed '/./,$!d')
if [ -z "$notes" ]; then
  echo "No release notes for $version in $file: add a \"## [$version] - DATE\" section." >&2
  exit 1
fi
printf '%s\n' "$notes"
