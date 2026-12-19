ARG RUST_IMAGE=rust:1.97-bookworm
ARG RUNTIME_IMAGE=public.ecr.aws/docker/library/debian:trixie-slim

FROM ${RUST_IMAGE} AS build
WORKDIR /work
COPY Cargo.toml Cargo.lock ./
COPY client/ client/
COPY server/ server/
COPY backup/ backup/
COPY sdk/ sdk/
COPY libs/ libs/
COPY vendor/ vendor/
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/work/target,sharing=locked \
    cargo build --release --locked --workspace --bins && \
    mkdir /bin-out && cp target/release/rfrpc target/release/rfrps target/release/rfrp-backup /bin-out/

FROM scratch AS binaries
COPY --from=build /bin-out/ /

FROM ${RUNTIME_IMAGE} AS runtime
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /bin-out/rfrp-backup /usr/local/bin/
COPY LICENSE /usr/share/doc/rfrp/LICENSE
COPY vendor/gtmpl-ng/LICENSE /usr/share/doc/rfrp/gtmpl-ng.LICENSE
COPY vendor/gtmpl_value_ng/LICENSE /usr/share/doc/rfrp/gtmpl_value_ng.LICENSE
WORKDIR /etc/rfrp
RUN chown 65532:65532 /etc/rfrp && chmod 700 /etc/rfrp
ENV RFRP_NONINTERACTIVE=1
USER 65532:65532

FROM runtime AS client
USER root
RUN install -d -m 0700 -o 65532 -g 65532 /var/lib/rfrp
USER 65532:65532
COPY --from=build /bin-out/rfrpc /usr/local/bin/
ENTRYPOINT ["/usr/local/bin/rfrpc"]

FROM runtime AS server
COPY server/src/dashboard/assets/vue-license.txt /usr/share/doc/rfrp/vue.LICENSE
COPY --from=build /bin-out/rfrps /usr/local/bin/
ENTRYPOINT ["/usr/local/bin/rfrps"]
