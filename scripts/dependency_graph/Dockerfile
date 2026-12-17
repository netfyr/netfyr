FROM docker.io/library/rust:1.100.0-bookworm@sha256:75d26c23c24cc6ea1cdabf0714a6bff8fd7bf3248716043fd7ae86dac7f41b94

# The upstream DOT printer identifies nodes by display path. Use the graph's
# node indices instead, and keep the analyzer and its dependencies locked.
WORKDIR /build
RUN curl -fsSLo modules.crate https://static.crates.io/crates/cargo-modules/cargo-modules-0.28.0.crate && \
    echo "7c651d368db451b274b1d249e0ecae4883e21b90ea0a8d28c84acf6a48956927  modules.crate" | sha256sum -c - && \
    tar -xzf modules.crate --strip-components=1 && \
    rustup component add rust-src
COPY printer.rs src/command/dependencies/printer.rs
RUN CARGO_PROFILE_DEV_DEBUG=0 cargo install --locked --debug --path . && rm -r target

COPY analyze.py /analyze.py
ENV HOME=/tmp CARGO_HOME=/tmp/cargo CARGO_TARGET_DIR=/tmp/target RUSTUP_TOOLCHAIN=1.100.0
WORKDIR /source
USER 1000:1000
ENTRYPOINT ["python3", "-I", "/analyze.py"]
