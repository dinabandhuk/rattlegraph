#!/bin/sh
# Writes WORKSPACE/.rattlegraph/exact.tsv, the compiler's own references.
#
#   scripts/exact.sh WORKSPACE [PATTERN]      (PATTERN defaults to //...)
#
# It first compiles every library under PATTERN, tests included, without proving anything, and reads
# just what that build leaves. The reader uses the compiler's private crates, so it is copied into the
# Rattle checkout (rattle/playground/rg_refs, which the checkout's git is told to ignore) and built
# there. RATTLE names the checkout; by default it is the one beside this repository.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
workspace=$(cd "${1:?usage: exact.sh WORKSPACE [PATTERN]}" && pwd)
pattern=${2:-//...}
checkout=$(cd "${RATTLE:-$here/../rattle}" && pwd)
into=$checkout/rattle/playground/rg_refs

mkdir -p "$into/src"
cmp -s "$here/refs/BUILD.rattle.bazel" "$into/BUILD.bazel" || cp "$here/refs/BUILD.rattle.bazel" "$into/BUILD.bazel"
cmp -s "$here/refs/src/main.rt" "$into/src/main.rt" || cp "$here/refs/src/main.rt" "$into/src/main.rt"
exclude=$checkout/.git/info/exclude
[ ! -f "$exclude" ] || grep -qx 'rattle/playground/rg_refs/' "$exclude" || echo 'rattle/playground/rg_refs/' >>"$exclude"
(cd "$checkout/rattle" && bazel build --check_visibility=false //playground/rg_refs:refs)

mkdir -p "$workspace/.rattlegraph"
out=$workspace/.rattlegraph/exact.tsv
cd "$workspace"
targets=$(bazel query "kind('^_library rule', $pattern)" | grep -v '^//playground/rg_refs:' || true)
[ -n "$targets" ] || { echo "no libraries under $pattern" >&2; exit 1; }
# A file edited from here on is newer than this, and so counts as changed.
started=$(date +%s)
# Target names have no spaces, nor do Bazel's output paths.
bazel build --output_groups=code $targets
root=$(bazel info execution_root)
files=$(bazel cquery --output_groups=code --output=files "set($targets)" | grep '\.rtb$')
# The workspace's own crates are read in full; its dependencies only for their names.
own=$(echo "$files" | grep -v '/external/' | sed "s|^|$root/|")
deps=$(echo "$files" | grep '/external/' | sed "s|^|$root/|" || true)
"$checkout/rattle/bazel-bin/playground/rg_refs/refs" -t "$started" $own -n $deps >"$out.new"
mv "$out.new" "$out"
echo "$(grep -c '^has' "$out") functions covered in $out"
