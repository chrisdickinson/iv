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

# Runs ivcli; with no arguments, opens the TUI.
run *args:
	just cargo run --quiet -p ivcli -- "$@"

# Runs ivcli without postgres, keeping conversations in memory.
memory *args:
	just cargo run --quiet -p ivcli -- --memory "$@"

test *args:
	just cargo test --workspace "$@"

# Builds ivcli and an image of iv.kdl from a snapshot of the working tree,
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
	(cd target/driver/src && CARGO_TARGET_DIR=../target cargo build --quiet -p ivcli)
	./target/driver/target/debug/ivcli -c target/driver/src/iv.kdl \
		build -o target/driver/harness.ivimg

# Runs the `driver` build and image against this workspace, with this
# workspace's runner.kdl, e.g.
# `just drive call --new-session assistant '{"message": "..."}'`.
@drive *args:
	./target/driver/target/debug/ivcli --image target/driver/harness.ivimg "$@"

# Opens psql against the local database.
psql: setup
	docker compose exec postgres psql -U iv iv

down:
	docker compose down

# Destroys the local database.
[confirm]
nuke:
	docker compose down --volumes
