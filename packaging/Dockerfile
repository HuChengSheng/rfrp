# Reuse the exact Linux release payload. No target architecture code runs during assembly.
ARG TARGETARCH
FROM public.ecr.aws/docker/library/debian:trixie-slim@sha256:8aa5a7bf5a1955bddbe7d74fcdd0b91ab30e74362a8b73af672b0481b35b44a0 AS runtime
COPY ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY licenses/ /usr/share/doc/rfrp/
COPY --chown=65532:65532 --chmod=0700 config/ /etc/rfrp/
WORKDIR /etc/rfrp
ENV RFRP_NONINTERACTIVE=1
USER 65532:65532

FROM runtime AS rfrpc
ARG TARGETARCH
# Seed a new named state volume for the non-root client, separate from read-only configuration.
COPY --chown=65532:65532 --chmod=0700 config/ /var/lib/rfrp/
COPY --chmod=0755 ${TARGETARCH}/rfrpc /usr/local/bin/
COPY --chmod=0755 ${TARGETARCH}/rfrp-backup /usr/local/bin/
ENTRYPOINT ["/usr/local/bin/rfrpc"]

FROM runtime AS rfrps
ARG TARGETARCH
COPY --chmod=0755 ${TARGETARCH}/rfrps /usr/local/bin/
COPY --chmod=0755 ${TARGETARCH}/rfrp-backup /usr/local/bin/
ENTRYPOINT ["/usr/local/bin/rfrps"]
