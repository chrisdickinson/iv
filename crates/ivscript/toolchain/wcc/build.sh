#!/bin/bash
# Experimental: builds xcc's wcc into a script toolchain's wcc/, for
# IV_SCRIPT_CC=wcc. wcc itself is built natively (it compiles its own libc),
# then as a WASI command by clang with wasi-libc, whose malloc is ~35x faster
# for wcc than wcc's own. Needs a native clang that targets wasm32 and llvm-ar
# (Homebrew's llvm).
#
# build.sh <toolchain dir>
set -euo pipefail
xcc_rev=761375d2841ec3648dd3d53dd6a3b9a2f9e2eb55
here=$(cd "$(dirname "$0")" && pwd)
tc=$1
llvm=${LLVM:-/opt/homebrew/opt/llvm/bin}
src="$tc/src/xcc"
if [ ! -d "$src" ]; then
	git clone --quiet https://github.com/tyfkda/xcc.git "$src"
fi
git -C "$src" checkout --quiet -- .
git -C "$src" checkout --quiet "$xcc_rev"
git -C "$src" apply "$here/wcc-exnref.patch"
PATH="$llvm:$PATH" make -C "$src" -j8 wcc >/dev/null
x="$src/src"
srcs=()
for f in util/table util/util util/archive cpp/preprocessor cpp/pp_parser cpp/macro \
	wcc/emit_wasm wcc/wasm_linker wcc/wcc_builtin wcc/traverse wcc/traverse_setjmp wcc/wcc \
	wcc/wcc_util wcc/gen_wasm wcc/gen_wasm_expr wcc/wasm_obj cc/frontend/ast \
	cc/frontend/initializer cc/frontend/lexer cc/frontend/cc_misc cc/frontend/type \
	cc/frontend/parser_type cc/frontend/parser_expr cc/frontend/fe_misc cc/frontend/var \
	cc/frontend/parser cc/frontend/expr; do
	srcs+=("$x/$f.c")
done
rm -rf "$tc/wcc"
mkdir -p "$tc/wcc"
"$llvm/clang" --target=wasm32-wasip1 --sysroot="$tc/usr" -resource-dir="$tc/usr" -O2 \
	-D_DEFAULT_SOURCE -D_WASI_EMULATED_PROCESS_CLOCKS -Wno-everything \
	-I"$x/util" -I"$x/cpp" -I"$x/cc/frontend" -DXCC_TARGET_ARCH=XCC_ARCH_WASM \
	"${srcs[@]}" "$here/compat/wasi_tmp.c" -o "$tc/wcc/wcc.wasm" \
	-lwasi-emulated-process-clocks -lc-printscan-long-double
cp -R "$src/include" "$src/lib" "$tc/wcc/"
mkdir -p "$tc/wcc/compat/sys"
cp "$here/compat/prelude.h" "$here/compat/dirent.h" "$here/compat/wstubs.c" "$tc/wcc/compat/"
cp "$here/compat/sys/mman.h" "$tc/wcc/compat/sys/"
echo "wrote $tc/wcc" >&2
