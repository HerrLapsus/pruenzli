FROM rust:1-bookworm

RUN apt-get update && apt-get install -y --no-install-recommends \
    git \
    pkg-config \
    libgtk-3-dev \
    libxkbcommon-dev \
    libgl1-mesa-dev \
    libxcb-render0-dev \
    libxcb-shape0-dev \
    libxcb-xfixes0-dev \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

RUN rustup component add rustfmt clippy

RUN useradd -m -s /bin/bash dev \
    && mkdir -p /usr/local/cargo/registry /usr/local/cargo/git \
    && chown -R dev:dev /usr/local/cargo
ENV PATH="/usr/local/cargo/bin:${PATH}"
USER dev
WORKDIR /workspace
