# firewhen as a static musl binary on busybox (SPEC.md §2, §14), for CI or any host where a
# container suits; on a desktop or server it can run natively instead (scripts/install.sh).
# From the repository root:
#   docker build -f docker/Dockerfile -t firewhen .
# Behind a proxy that re-signs TLS, pass its root certificate as the `ca` secret:
#   docker build --secret id=ca,src=<root.pem> -f docker/Dockerfile -t firewhen .
# Run it with a volume for its data:
#   docker run -d --init -p 127.0.0.1:7790:7790 -v firewhen:/data -e TZ=Europe/London firewhen
# - `--init` (compose: `init: true`) reaps the background processes that rules' commands leave
#   behind; firewhen as PID 1 doesn't, so they would pile up as zombies.
# - It runs as the unprivileged user 65534 (nobody), which owns /data: a new named volume takes
#   that owner. On a Linux host, to bind-mount a host folder instead, run as its owner, so
#   firewhen can write there and its files stay yours:
#   `--user "$(id -u):$(id -g)" -v "$PWD/data:/data"`.
# - File triggers poll (FIREWHEN_FILE_WATCH=poll): when Docker runs in a VM, host edits in a
#   bind mount may give no file events (Colima with `mountInotify: false`). On a Linux host with
#   a local bind mount or a volume, use `-e FIREWHEN_FILE_WATCH=native`.
# - Schedules use UTC unless you set `TZ` (as above) or `tz:` in firewhen.yaml.
# - Publish it on the same port (`-p 127.0.0.1:7790:7790`); another host port must be added to
#   FIREWHEN_ALLOWED_HOSTS (e.g. `127.0.0.1:7793`), or the Host check refuses requests.

FROM rust:1.100-alpine AS builder

# The optional extra root certificate, trusted before anything touches the network (apk, cargo).
RUN --mount=type=secret,id=ca \
    if [ -s /run/secrets/ca ]; then cat /run/secrets/ca >> /etc/ssl/certs/ca-certificates.crt; fi
ENV CARGO_HTTP_CAINFO=/etc/ssl/certs/ca-certificates.crt

RUN apk add --no-cache musl-dev binutils

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates crates
COPY web web
COPY examples examples

# target/ is a cache mount, so the binary is copied out in the same step.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p firewhen \
 && cp target/release/firewhen /firewhen

# busybox has no dynamic loader: refuse a binary with an INTERP program header.
RUN readelf -l /firewhen > /tmp/phdrs \
 && if grep -q INTERP /tmp/phdrs; then echo "firewhen is not statically linked" >&2; exit 1; fi \
 && rm /tmp/phdrs

# The bare binary, for release archives (.github/workflows/ci.yml):
#   docker build -f docker/Dockerfile --target binary -o out .
FROM scratch AS binary
COPY --from=builder /firewhen /firewhen

# The image (the default target).
FROM busybox:1.37-musl
COPY --from=builder /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=builder /firewhen /usr/local/bin/firewhen
RUN mkdir /data && chown 65534:65534 /data
USER 65534:65534
ENV FIREWHEN_DATA=/data \
    FIREWHEN_LISTEN=0.0.0.0:7790 \
    FIREWHEN_FILE_WATCH=poll \
    SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt
EXPOSE 7790
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s \
  CMD ["wget", "-q", "-O-", "http://127.0.0.1:7790/healthz"]
ENTRYPOINT ["firewhen"]
CMD ["serve"]
