# syntax=docker/dockerfile:1
# Builds the module against the very tree that coreX's Angie was compiled in,
# and tests it in the image that coreX runs. scripts/build.sh passes both in:
#   angie-build  the stage of that name in corex-plat's angie/Dockerfile
#   angie        the finished image
FROM rust:1.100-slim-trixie AS source
RUN apt-get update && apt-get install -y --no-install-recommends \
        git ca-certificates libclang-dev libpcre2-dev zlib1g-dev \
    && rm -rf /var/lib/apt/lists/* \
    && rustup component add rustfmt clippy
COPY --from=angie-build /opt/awslc /opt/awslc
COPY --from=angie-build /build /build
RUN ln -s /build/angie-* /angie && mkdir /out
ENV NGINX_BUILD_DIR=/angie/objs
WORKDIR /src
# All crates, before the two stages below would get them at the same time.
COPY Cargo.toml Cargo.lock ./
COPY image/Cargo.toml image/
RUN mkdir -p src image/src && touch src/lib.rs image/src/lib.rs && cargo fetch --locked
COPY build.rs rustfmt.toml ./
COPY src src
COPY image image

# These two stages run at the same time.
FROM source AS check
RUN --mount=type=cache,target=/src/target,id=recode-check \
    set -e; \
    cargo fmt --all --check; \
    cargo clippy --locked --workspace --all-features --all-targets -- -D warnings; \
    cargo test --locked --workspace; \
    cp /angie/objs/ngx_auto_config.h /out/

FROM source AS build
RUN --mount=type=cache,target=/src/target,id=recode-build \
    set -e; \
    cargo build --locked --release --features test-hooks; \
    cp target/release/libngx_http_recode_module.so /out/ngx_http_recode_module_test.so; \
    cargo build --locked --release; \
    cp target/release/libngx_http_recode_module.so /out/ngx_http_recode_module.so; \
    cargo build --locked --release -p recode-image --example recode; \
    cp target/release/examples/recode /out/recode

FROM scratch AS module
COPY --from=build /out/ngx_http_recode_module.so /

FROM angie AS test
RUN apt-get update && apt-get install -y --no-install-recommends \
        python3-pytest python3-pytest-xdist python3-pil python3-numpy python3-brotli python3-zstandard \
    && rm -rf /var/lib/apt/lists/*
COPY --from=check /out /out
COPY --from=build /out /out
ENV PYTHONDONTWRITEBYTECODE=1
# Never more tests at once than processors: the threads that convert have a low
# priority, get no time then, and tests that wait for them fail.
ENTRYPOINT ["python3", "-m", "pytest", "-p", "no:cacheprovider", "-q", "-n", "auto", "--maxprocesses", "5", \
    "-W", "error::pytest.PytestUnhandledThreadExceptionWarning"]
CMD ["/tests"]
