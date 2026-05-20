# Caddy with the route53 DNS provider plugin baked in. Needed for the
# DNS-01 challenge that lets Caddy issue a wildcard cert for
# *.darude.example.com.
#
# Build context: this directory.
#   docker build -f caddy.Dockerfile -t darude-caddy .

FROM caddy:2-builder AS build
RUN xcaddy build \
    --with github.com/caddy-dns/route53

FROM caddy:2
COPY --from=build /usr/bin/caddy /usr/bin/caddy
