FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
    bash \
    ca-certificates \
    iproute2 \
    netcat-openbsd \
    openssh-server \
    procps \
    python3 \
    socat \
    tigervnc-standalone-server \
    tigervnc-tools \
    x11-xserver-utils \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /run/sshd /home/probe/.ssh /tmp/.X11-unix \
    && chmod 1777 /tmp/.X11-unix \
    && useradd -m -s /bin/bash probe \
    && chown -R probe:probe /home/probe

COPY entrypoint.sh /usr/local/bin/blick-probe-entrypoint.sh
RUN chmod +x /usr/local/bin/blick-probe-entrypoint.sh

ENTRYPOINT ["/usr/local/bin/blick-probe-entrypoint.sh"]
