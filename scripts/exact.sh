#!/bin/sh
# Writes WORKSPACE/.rattlegraph/exact.tsv, the compiler's own references, from the compiled files that
# builds have left in WORKSPACE/bazel-bin. Build what you want covered first.
#
#   scripts/exact.sh WORKSPACE [RATTLE_CHECKOUT]
#
# The reader uses the compiler's private crates, so it is copied into the Rattle checkout
# (rattle/playground/rg_refs, which the checkout's git is told to ignore) and built there.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
workspace=$(cd "${1:?usage: exact.sh WORKSPACE [RATTLE_CHECKOUT]}" && pwd)
checkout=$(cd "${2:-$here/../rattle}" && pwd)
into=$checkout/rattle/playground/rg_refs

mkdir -p "$into/src"
cmp -s "$here/refs/BUILD.rattle.bazel" "$into/BUILD.bazel" || cp "$here/refs/BUILD.rattle.bazel" "$into/BUILD.bazel"
cmp -s "$here/refs/src/main.rt" "$into/src/main.rt" || cp "$here/refs/src/main.rt" "$into/src/main.rt"
exclude=$checkout/.git/info/exclude
[ ! -f "$exclude" ] || grep -qx 'rattle/playground/rg_refs/' "$exclude" || echo 'rattle/playground/rg_refs/' >>"$exclude"
(cd "$checkout/rattle" && bazel build --check_visibility=false //playground/rg_refs:refs)

# The workspace's own crates are read in full; its dependencies only for their names.
list() { find -H "$workspace/bazel-bin" -name '*.rtb' ! -path '*.runfiles/*' ! -path '*/playground/rg_refs/*' "$@"; }
mkdir -p "$workspace/.rattlegraph"
out=$workspace/.rattlegraph/exact.tsv
# Word splitting is meant: bazel-bin paths have no spaces.
"$checkout/rattle/bazel-bin/playground/rg_refs/refs" \
    $(list ! -path "$workspace/bazel-bin/external/*") -n $(list -path "$workspace/bazel-bin/external/*") >"$out.new"
mv "$out.new" "$out"
echo "$(grep -c '^has' "$out") functions covered in $out"
