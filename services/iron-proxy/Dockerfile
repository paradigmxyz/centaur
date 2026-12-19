# syntax=docker/dockerfile:1.7

FROM ironsh/iron-proxy:0.65.0@sha256:f27364d022e255a3454f997679f1d8a0eb103eeac56bd58735e20a46ac9488fe AS upstream

# Keep the pinned proxy binary on Alpine 3.24 until Amazon Inspector supports Alpine 3.25.
FROM alpine:3.24@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf

USER root
RUN --mount=type=cache,target=/var/cache/apk,sharing=locked \
    apk add --update-cache --cache-dir /var/cache/apk ca-certificates curl jq openssl

COPY --from=upstream /usr/local/bin/iron-proxy /usr/local/bin/iron-proxy

COPY services/iron-proxy/iron-proxy.yaml /usr/local/share/iron-proxy/proxy.yaml.default
COPY services/iron-proxy/iron-proxy-tenancy.yaml /usr/local/share/iron-proxy/tenancy.yaml
COPY --chmod=755 services/iron-proxy/entrypoint.sh /entrypoint.sh

EXPOSE 8080

ENTRYPOINT ["/entrypoint.sh"]
