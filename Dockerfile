FROM python:3.12-slim-bookworm AS runtime
ENV PYTHONUNBUFFERED=1 PYTHONDONTWRITEBYTECODE=1
WORKDIR /app
COPY requirements.txt .
RUN python -m pip install --no-cache-dir --disable-pip-version-check -r requirements.txt
COPY --chmod=0644 library_mix.py tidal.py ./
RUN mkdir /data && chown 65532:65532 /data && chmod 700 /data

FROM rust:1-bookworm AS toolchain
FROM runtime AS builder
COPY --from=toolchain /usr/local/cargo /usr/local/cargo
COPY --from=toolchain /usr/local/rustup /usr/local/rustup
ENV PATH="/usr/local/cargo/bin:${PATH}" RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PYO3_PYTHON=/usr/local/bin/python
RUN apt-get update && apt-get install -y --no-install-recommends build-essential && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo test --locked --release && cargo build --locked --release

FROM runtime
COPY --from=builder /app/target/release/navibeat /usr/local/bin/navibeat
USER 65532:65532
EXPOSE 5280
CMD ["navibeat"]
