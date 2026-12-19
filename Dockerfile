# syntax=docker/dockerfile:1
#
# VIA Rail GTFS-RT: one static musl binary in a distroless, non-root image.
#
#   docker build -t via-rail-gtfs-rt:dev .
#   docker build --build-arg OCI_VERSION=0.1.0 --build-arg OCI_REVISION="$(git rev-parse HEAD)" -t via-rail-gtfs-rt:0.1.0 .
#
# Every base image is pinned by tag and digest. The digest is the multi-arch index digest, so the
# same Dockerfile builds linux/amd64 and linux/arm64. To refresh a digest after reviewing a new
# base image:
#
#   docker buildx imagetools inspect rust:1.100-alpine                   # first "Digest:" line
#   docker buildx imagetools inspect gcr.io/distroless/static:nonroot    # first "Digest:" line
#
# Build prerequisites inside the builder: ring compiles C and assembly through `cc` (Alpine's
# gcc and musl-dev, already in the rust:alpine image), and build.rs runs the prebuilt `protoc`
# from protoc-bin-vendored, so no protobuf package is needed.
#
# The Rust version is pinned to 1.100 here (the image tag) and in rust-toolchain.toml and the CI
# workflow. Bumping it is a deliberate act: change all three and refresh the digest below.
# rust-toolchain.toml itself is not copied into the build; the toolchain is the one the pinned base
# image ships, so rustup never fetches anything at build time.

ARG OCI_VERSION=dev
ARG OCI_REVISION=unknown

# -------------------------------------------------------------------------------------------------
# Stage 1: builder
# -------------------------------------------------------------------------------------------------
FROM rust:1.100-alpine@sha256:8d0e82abfdf9a38071e07cabc5afba4ddbe077631a80e4e742a760c38beadc33 AS builder

WORKDIR /build

# Dependency layer: manifests, lockfile, build.rs and its proto input, with a placeholder library
# and binary. It is rebuilt only when one of those changes, not when src/ changes.
COPY Cargo.toml Cargo.lock build.rs ./
COPY proto ./proto
RUN mkdir src \
    && echo '' > src/lib.rs \
    && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

# The real sources. touch makes cargo see them as newer than the placeholder build.
COPY src ./src
RUN touch src/lib.rs src/main.rs \
    && cargo build --release --locked \
    && strip target/release/via-rail-gtfs-rt \
    && mkdir -p /out/data \
    && cp target/release/via-rail-gtfs-rt /out/via-rail-gtfs-rt

# -------------------------------------------------------------------------------------------------
# Stage 2: runtime. Only the binary and an empty /data owned by the non-root user.
# -------------------------------------------------------------------------------------------------
FROM gcr.io/distroless/static:nonroot@sha256:8ce6dd87e9823c5b48dcfb2c8604714ccb351ce59607327bcc4957448da279b5

ARG OCI_VERSION
ARG OCI_REVISION

LABEL org.opencontainers.image.title="via-rail-gtfs-rt" \
      org.opencontainers.image.description="Live GTFS-Realtime feeds (TripUpdates, VehiclePositions, Alerts) for VIA Rail, built from VIA's public tracker JSON and static GTFS" \
      org.opencontainers.image.source="https://github.com/TracksideTransport/VIA-Rail-GTFS-RT" \
      org.opencontainers.image.licenses="AGPL-3.0-only" \
      org.opencontainers.image.version="${OCI_VERSION}" \
      org.opencontainers.image.revision="${OCI_REVISION}" \
      ca.viarail.data-attribution="Contains information licensed under the Open Government Licence - Canada v2.0 (VIA Rail Canada)"

COPY --from=builder /out/via-rail-gtfs-rt /via-rail-gtfs-rt
COPY --from=builder --chown=65532:65532 /out/data /data
# The service's license and the notices of the Rust crates compiled into the binary travel with
# it. scripts/verify-release-image.sh checks both are byte-identical to the repository's copies.
COPY LICENSE THIRD_PARTY_LICENSES.html /licenses/

USER 65532:65532
WORKDIR /
# No VOLUME instruction: some platforms (Railway) refuse to build a Dockerfile that has one. Mount a
# volume on /data yourself. A new named volume starts with the empty, 65532-owned /data from this
# image; with a read-only root file system and no mount, the service cannot write generations.
EXPOSE 8080

# No HEALTHCHECK: the image has no shell or curl. Orchestrators should probe GET /readyz.
ENTRYPOINT ["/via-rail-gtfs-rt"]
