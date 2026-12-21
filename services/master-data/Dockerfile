FROM rust:1.100.0-bookworm@sha256:ade39a710ef85f3506cffcfec3e8a24ba090badef1dff2fb798f71d878833fea AS chef
RUN cargo install cargo-chef --version 0.1.78 --locked
WORKDIR /src

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path /recipe.json

FROM chef AS build
COPY --from=planner /recipe.json /recipe.json
COPY third-party/nkeys-compat/ third-party/nkeys-compat/
RUN cargo chef cook --locked --release -p master-data --recipe-path /recipe.json
COPY . .
RUN cargo build --locked --release -p master-data

FROM debian:bookworm-20261104-slim@sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc
# Apply pending Debian security updates; the pinned base lags behind them.
# CI passes the ISO week, so this layer is rebuilt at least weekly.
ARG SECURITY_REFRESH=
RUN echo "Debian security refresh: ${SECURITY_REFRESH:-unset}" \
    && apt-get update \
    && apt-get upgrade -y --no-install-recommends \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /src/target/release/master-data /usr/local/bin/master-data
# The synthetic seed; `nabsctl demo-data` copies it out and runs it against the owner APIs.
COPY tools/seed/seed_master_data.py tools/seed/demo_history.py tools/seed/master_data_words.json \
     tools/seed/master_data_words_de.json tools/seed/demo_structure.py tools/seed/bookstore.py \
     tools/seed/demo_tags.py tools/seed/demo_images.py \
     /opt/nabs/seed/
COPY tools/seed/images/ /opt/nabs/seed/images/
# GET /v1/version reports the build; publish passes both (platform#307).
ARG NABS_BUILD_COMMIT=
ARG NABS_BUILD_DATE=
ENV NABS_BUILD_COMMIT=$NABS_BUILD_COMMIT NABS_BUILD_DATE=$NABS_BUILD_DATE
USER 10001:10001
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/master-data"]
