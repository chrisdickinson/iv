#!/usr/bin/env just --justfile
set positional-arguments
set dotenv-load

_help:
	just -l

cargo *args: setup
	cargo "$@"

setup:
	#!/bin/bash
	# goal of this recipe is to install all necessary tools to run builds locally
	# it must execute quickly and silently
	# if we need containers, it should set them up
	# if we need migrations against a db, it should set them up (sqlx)
	# if we need 3rd party packages it should call a just submodule in `utils/` to install
	# needed tools (`cargo install <foo>`, `brew install <bar>`; sub-recipes should tag [macos]
	# or [linux])
	#
	# Migrations run when ivcli connects, so only the container is managed here.
	set -euo pipefail
	if ! docker info >/dev/null 2>&1; then
		echo "warning: docker is not running; postgres is unavailable (ivcli --memory works without it)" >&2
		exit 0
	fi
	if [ -z "$(docker compose ps --status running --quiet postgres 2>/dev/null)" ]; then
		docker compose up --detach --wait --quiet-pull postgres >/dev/null 2>&1
	fi

# Runs ivcli; with no arguments, opens the TUI. This checkout's ivsrv goes
# first on the PATH, for the runners' `command "ivsrv" "tools"`.
run *args:
	just cargo build --quiet -p ivcli -p ivsrv
	PATH="$PWD/target/debug:$PATH" ivcli "$@"

# Runs ivcli without postgres, keeping conversations in memory.
memory *args:
	just run --memory "$@"

# Opens an example's TUI, e.g. `just example sandbox`, or
# `just example chat runner-qwen` for another of its runners.
example name runner="runner":
	just memory --no-nvim -c "examples/$1/iv.kdl" -r "examples/$1/$2.kdl"

test *args:
	just cargo test --workspace "$@"

# Builds ivcli, ivsrv and an image of iv.kdl from a snapshot of the working tree,
# for driving agents that edit this workspace: their half-finished changes
# (e.g. a new migration, or an edit to iv.kdl) can't reach the harness
# running them. Rebuild when the harness changes.
driver: setup
	#!/bin/bash
	set -euo pipefail
	rm -rf target/driver/src
	mkdir -p target/driver/src
	git ls-files --cached --others --exclude-standard \
		| while IFS= read -r file; do [ -e "$file" ] && printf '%s\n' "$file"; done \
		| tar -cf - -T - | tar -xf - -C target/driver/src
	(cd target/driver/src && CARGO_TARGET_DIR=../target cargo build --quiet -p ivcli -p ivsrv)
	./target/driver/target/debug/ivcli -c target/driver/src/iv.kdl \
		build -o target/driver/harness.ivimg

# Runs the `driver` build and image against this workspace, with this
# workspace's runner.kdl, e.g.
# `just drive call --new-session assistant '{"message": "..."}'`.
@drive *args:
	PATH="$PWD/target/driver/target/debug:$PATH" ivcli --image target/driver/harness.ivimg "$@"

# Builds the toolchain scripts compile with (patch `script` nodes), into
# $IV_SCRIPT_TOOLCHAIN or ~/.cache/iv/script-toolchain: YoWASP's LLVM, a WASI
# build of clang and wasm-ld, and Porffor's compiler, compiled to C by
# Porffor itself under Node and to Wasm by that LLVM. Once built, compiling
# a script needs neither Node nor a native compiler. Skips what's built.
script-toolchain:
	#!/bin/bash
	set -euo pipefail
	porffor_rev=09fd45a0898e845950c883cbe124c1d7b883f96e
	yowasp=22.0.0-git20695-13
	dir="${IV_SCRIPT_TOOLCHAIN:-${XDG_CACHE_HOME:-$HOME/.cache}/iv/script-toolchain}"
	mkdir -p "$dir/src"
	if [ ! -e "$dir/llvm.wasm" ] || [ ! -d "$dir/usr" ]; then
		echo "fetching @yowasp/clang@$yowasp" >&2
		rm -rf "$dir/src/yowasp" "$dir/usr"
		mkdir -p "$dir/src/yowasp" "$dir/usr"
		(cd "$dir/src/yowasp" && npm pack --silent "@yowasp/clang@$yowasp" >/dev/null && tar -xzf yowasp-clang-*.tgz)
		cp "$dir/src/yowasp/package/gen/llvm.core.wasm" "$dir/llvm.wasm"
		tar -xf "$dir/src/yowasp/package/gen/llvm-resources.tar" -C "$dir/usr"
	fi
	if [ ! -e "$dir/porfc.wasm" ]; then
		if [ ! -d "$dir/src/porffor" ]; then
			git clone --quiet https://github.com/CanadaHonk/porffor.git "$dir/src/porffor"
		fi
		git -C "$dir/src/porffor" checkout --quiet "$porffor_rev"
		cp crates/ivscript/toolchain/porfc.js crates/ivscript/toolchain/porfc_shim.js "$dir/src/porffor/"
		echo "compiling Porffor's compiler to C" >&2
		node --experimental-import-text --no-warnings crates/ivscript/toolchain/bootstrap.mjs "$dir/src/porffor" "$dir/porfc.c"
		echo "compiling it to Wasm (a few minutes, once)" >&2
		cargo run --quiet --release -p ivscript --bin ivscript-toolchain -- "$dir"
		rm "$dir/porfc.c"
	fi

# Opens psql against the local database.
psql: setup
	docker compose exec postgres psql -U iv iv

down:
	docker compose down

# Destroys the local database.
[confirm]
nuke:
	docker compose down --volumes

# Builds iv-voice, the dictation MCP server (macOS 26+), into
# target/iv-voice, where runner.kdl's `implement Voice` finds it.
[macos]
voice:
	swift build -c release --package-path utils/iv-voice
	mkdir -p target
	cp "$(swift build -c release --package-path utils/iv-voice --show-bin-path)/iv-voice" target/iv-voice
