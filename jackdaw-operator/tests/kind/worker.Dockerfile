# The kind test's worker, built on the server image's `builder` stage so that its dependencies are already compiled.
# The build context is this folder.
FROM localhost/jackdaw-builder:kind-test AS build
COPY worker.rs jackdaw-operator/examples/kind_worker.rs
RUN cargo build --release --locked -p jackdaw-operator --example kind_worker && \
    cp target/release/examples/kind_worker /worker

FROM docker.io/library/alpine:3
COPY --from=build /worker /worker
USER 65532:65532
ENTRYPOINT ["/worker"]
