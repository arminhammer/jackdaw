# The jackdaw server (`jackdaw-operator`): the web UI, the HTTP and MCP APIs and the WorkflowRun API, over a store that
# workers share. The Helm chart in chart/ deploys this image.
#
# Build from the repository root (the build context is the whole workspace):
#   docker buildx build -f jackdaw-operator/Dockerfile -t jackdaw-operator:latest .
# The ignore rules live in jackdaw-operator/Dockerfile.dockerignore.

# The web UI, which the server embeds when it is compiled.
FROM --platform=$BUILDPLATFORM docker.io/library/node:24-alpine AS web
WORKDIR /build/web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY web ./
RUN npm run build

# The toolchain matches rust-toolchain.toml. Alpine, so the binary is linked against musl.
FROM docker.io/library/rust:1.99.0-alpine AS builder
# The C toolchain for ring and the bundled SQLite.
RUN apk add --no-cache musl-dev
WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY jackdaw/Cargo.toml jackdaw/build.rs ./jackdaw/
COPY jackdaw/src ./jackdaw/src
COPY jackdaw-macros/Cargo.toml ./jackdaw-macros/
COPY jackdaw-macros/src ./jackdaw-macros/src
COPY jackdaw-operator/Cargo.toml ./jackdaw-operator/
COPY jackdaw-operator/src ./jackdaw-operator/src
# The CLI is not built, but it is a member of the workspace: cargo needs its manifest and targets to load it. The same
# goes for the test targets the manifests declare.
COPY jackdaw-cli/Cargo.toml ./jackdaw-cli/
RUN mkdir -p jackdaw/tests jackdaw-cli/src jackdaw-cli/tests && \
    echo "fn main() {}" > jackdaw-cli/src/main.rs && \
    for crate in jackdaw jackdaw-cli; do \
      for t in $(sed -n '/^\[\[test\]\]/{n;s/name = "\(.*\)"/\1/p}' $crate/Cargo.toml); do \
        echo "fn main() {}" > "$crate/tests/$t.rs"; \
      done; \
    done
COPY --from=web /build/jackdaw/ui-dist ./jackdaw/ui-dist
RUN cargo build --release --locked -p jackdaw-operator && \
    cp target/release/jackdaw-operator /jackdaw-operator

FROM docker.io/library/alpine:3 AS final
RUN apk add --no-cache ca-certificates
COPY --from=builder /jackdaw-operator /usr/local/bin/jackdaw-operator
# A number, so that Kubernetes can tell it is not root.
USER 65532:65532
# Reachable from outside the container. There is no authentication: see chart/README.md.
ENV JACKDAW_LISTEN=0.0.0.0:8080
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/jackdaw-operator"]

LABEL org.opencontainers.image.title="jackdaw-operator"
LABEL org.opencontainers.image.description="The jackdaw workflow server"
LABEL org.opencontainers.image.source="https://github.com/arminhammer/jackdaw"
LABEL org.opencontainers.image.licenses="Apache-2.0"
