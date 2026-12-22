FROM rust:1.99-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim
# ca-certificates is not in slim, and the server verifies TLS to the decision
# model host and the optional LLM host with the system trust store (rustls-native-certs).
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --home /var/lib/decision-tree --create-home dtree
WORKDIR /var/lib/decision-tree
COPY --from=build /src/target/release/decision-tree /usr/local/bin/decision-tree
COPY data/seed.json /opt/decision-tree/data/seed.json
COPY static /opt/decision-tree/static
ENV DECISION_TREE_DB=/var/lib/decision-tree/db.sqlite3 \
    DECISION_TREE_SEED=/opt/decision-tree/data/seed.json \
    DECISION_TREE_STATIC_DIR=/opt/decision-tree/static \
    DECISION_TREE_BIND=0.0.0.0 \
    PORT=8768
# The container binds every interface, so the server refuses to start in open mode.
# Supply a key, or accept the risk explicitly:
#   docker run -e DECISION_TREE_INIT_SERVER_KEY=<6+ chars> -v decision-tree:/var/lib/decision-tree -p 8768:8768 decision-tree
#   docker run -e DECISION_TREE_ALLOW_OPEN=1 ...
# The volume must persist both db.sqlite3 and the sibling .decision-tree.key/.salt files.
VOLUME ["/var/lib/decision-tree"]
USER dtree
EXPOSE 8768
CMD ["decision-tree"]
