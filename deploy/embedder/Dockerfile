# Nothing but the binary: llama-server is statically linked against musl
# (cross-built with zig), so it needs no libc, no shell, and no base image.
# Put the static `llama-server` next to this file, then:
#   podman build -t mem0ri4n-embed:local .
FROM scratch
COPY llama-server /llama-server
ENTRYPOINT ["/llama-server"]
