# Tunnel server image: the pinned frp release on a plain Alpine base.
# Built locally by compose — no third-party frp image to trust; the
# checksums below come from the release's own frp_sha256_checksums.txt.
# The base is held still by digest, like the LB image's.
FROM alpine:3.22.8@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f

ARG TARGETARCH
ENV FRP_VERSION=0.72.1

RUN set -e; \
    case "$TARGETARCH" in \
      amd64) sha=2cd1ea94ad059d457d52a74a5346fa7807ed196187405e834f5547df20ee4394 ;; \
      arm64) sha=3e871c34999cc25a20078fe3ccd3e58c6bdd339abe7a07320c5431cb08f0ce2d ;; \
      *) echo "unsupported architecture: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    wget -qO /tmp/frp.tar.gz "https://github.com/fatedier/frp/releases/download/v${FRP_VERSION}/frp_${FRP_VERSION}_linux_${TARGETARCH}.tar.gz"; \
    echo "$sha  /tmp/frp.tar.gz" | sha256sum -c -; \
    tar -xzf /tmp/frp.tar.gz -C /tmp; \
    mv "/tmp/frp_${FRP_VERSION}_linux_${TARGETARCH}/frps" /usr/local/bin/frps; \
    rm -rf /tmp/frp*

ENTRYPOINT ["frps", "-c", "/etc/frp/frps.toml"]
