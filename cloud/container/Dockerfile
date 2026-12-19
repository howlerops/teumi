# Teumi cloud runtime: runs `teumi serve` inside a Cloudflare Container.
#
# The image is built from THIS directory (wrangler's build context) and
# copies a prebuilt server binary: build it first, on Ubuntu 24.04 or any
# glibc 2.39 host (the base image is Ubuntu 24.04 with git and CA
# certificates already installed, so the image build needs no network):
#   cargo build --release -p teumi-cli --bin teumi
#   mkdir -p cloud/container/.build
#   cp target/release/teumi cloud/container/.build/teumi
# then `npx wrangler deploy` in cloud/container (the workflow does both).
FROM buildpack-deps:noble-scm

COPY .build/teumi /usr/local/bin/teumi
COPY entrypoint.sh /entrypoint.sh

# Run as an unprivileged user; /workspace is the only tree it writes.
RUN chmod 0755 /usr/local/bin/teumi /entrypoint.sh \
    && useradd --create-home --uid 10001 teumi \
    && mkdir -p /workspace && chown teumi:teumi /workspace

ENV TEUMI_HOST_KIND=cloud
WORKDIR /workspace
USER teumi
ENTRYPOINT ["/entrypoint.sh"]
