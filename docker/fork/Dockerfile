# Production image of this fork: a statically linked glibc binary on an empty base.
#
# Built by `.github/workflows/release.fork.yml`, which puts the binary of each
# architecture at `docker/fork/bin/<arch>/static-web-server` (`amd64`, `arm64`)
# before building, so the image needs no download and no build stage.
FROM scratch

ARG TARGETARCH
ARG SERVER_VERSION=0.0.0

ENV SERVER_VERSION=${SERVER_VERSION}
# Serve `/public` unless `--root` says otherwise: the default `.` is `/` here,
# which would serve the binary itself.
ENV SERVER_ROOT=/public

# Artifacts lose the executable bit on download, so set it here
COPY --chmod=0755 ./docker/fork/bin/${TARGETARCH}/static-web-server /static-web-server
COPY ./docker/public /public

EXPOSE 8080

STOPSIGNAL SIGQUIT

ENTRYPOINT ["/static-web-server"]
