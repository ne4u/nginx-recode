# syntax=docker/dockerfile:1
# For scripts/fuzz.sh. libwebp, too, is built to notice a bad memory access.
FROM rustlang/rust:nightly-slim
RUN apt-get update && apt-get install -y --no-install-recommends clang llvm python3-pil python3-numpy g++ \
    && rm -rf /var/lib/apt/lists/*
RUN cargo install --locked cargo-fuzz
WORKDIR /src
ENV CC=clang CFLAGS="-fsanitize=address,undefined,fuzzer-no-link -fno-sanitize-recover=undefined -g -O1"
COPY image image
RUN --mount=type=cache,target=/src/image/fuzz/target \
    cd image && cargo fuzz build -O && cp fuzz/target/*/release/convert /convert
COPY tests/pictures.py image/fuzz/seeds.py ./
RUN python3 seeds.py /seeds
CMD ["/convert"]
