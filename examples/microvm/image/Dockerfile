# A checkout of iv with a warm debug build, and `ivcli serve` over it. MicroVMs
# start from a snapshot of this, running.
#
# Trixie, since iv's tests want a recent git and glibc.
FROM rust:1.99.1-trixie

RUN apt-get update \
    && apt-get install --yes --no-install-recommends ripgrep \
    && rm -rf /var/lib/apt/lists/* \
    && rustup component add clippy rustfmt

# The commit to build. Terraform sets it.
ARG REV
RUN git clone https://github.com/chrisdickinson/iv.git /work/iv \
    && git -C /work/iv checkout "$REV"
WORKDIR /work/iv

# Debug info is most of `target`, and nothing here runs a debugger.
ENV CARGO_PROFILE_DEV_DEBUG=0 CARGO_TERM_COLOR=never
RUN cargo build --workspace --all-targets --locked \
    && cp target/debug/ivcli /usr/local/bin/ivcli

ENV IV_LOG=/tmp/iv.log
EXPOSE 8080
# A VM's disk loads from the snapshot as it's read, at a few MB/s. AWS runs
# `--warm` once per image and has what it read ready for new VMs: here, what
# rebuilding everything above the lowest crate reads.
CMD ["ivcli", "serve", "--root", "/work/iv", "--listen", "0.0.0.0:8080", \
    "--warm", "touch crates/ivcore/src/lib.rs && cargo build --workspace --all-targets --locked"]
