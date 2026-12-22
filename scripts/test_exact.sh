#!/bin/sh
# Checks how rattlegraph reads exact.tsv, on a hand-written table. Needs a built rattlegraph, no compiler.
#
#   scripts/test_exact.sh [RATTLEGRAPH_BINARY]
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
bin=${1:-$here/bazel-bin/rattlegraph}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/a/src" "$work/.rattlegraph"
cat >"$work/a/src/lib.rt" <<'RT'
struct One;
struct Two;
impl One {
    #[total]
    fn ping(&self) {}
}
impl Two {
    fn ping(&self) {}
}
fn caller(x: One) {
    x.ping();
}
RT
source=$work/a/src/lib.rt
touch -d @1000 "$source"
printf 'has\ta::caller\t2000\nhas\ta::impl-One::ping\t2000\nhas\ta::impl-Two::ping\t2000\nsure\ta::caller\ta::impl-One::ping\n' \
    >"$work/.rattlegraph/exact.tsv"

fail=0
check() { # description, expected number of callers of One::ping and Two::ping listed as certain
    got=$("$bin" explore ping --root "$work" | grep -c '^  called by: caller' || true)
    if [ "$got" = "$2" ]; then echo "ok   $1"; else echo "FAIL $1: $got certain callers, wanted $2"; fail=1; fi
}
check "a fresh file gets the compiler's one callee" 1
touch -d @3000 "$source"
check "a new time with the same content still does" 1
echo '// edited' >>"$source"
touch -d @4000 "$source"
check "an edited file falls back to scope matching" 0
exit $fail
