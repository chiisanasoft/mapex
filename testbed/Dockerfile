# mapex の開発用イメージ。
#   - testbed: netns・ip6tnl・nftables と確認用ツール、DHCPv6-PD のクライアント（dhcpcd）
#     LAN 側のサービス：dnsmasq（dnsmasq-base。unit を含まないほう）、chrony
#   - ビルド: Rust（stable + nightly）と bpf-linker
# testbed のコンテナは --privileged --network none で起動する（testbed/docker-run.sh）。
# ビルドは別の一時コンテナ（特権なし・ネットワークあり）で行う。
FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive
RUN apt-get update && apt-get install -y --no-install-recommends \
        iproute2 nftables conntrack tcpdump iperf3 iputils-ping ethtool dhcpcd-base \
        python3 procps kmod ca-certificates curl \
        dnsmasq-base chrony \
        build-essential zstd \
    && rm -rf /var/lib/apt/lists/*

# Rust。eBPF 側は nightly（build-std）でビルドする（aya-template の前提と同じ）
ENV RUSTUP_HOME=/opt/rustup CARGO_HOME=/opt/cargo PATH=/opt/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable \
    && rustup toolchain install nightly --profile minimal --component rust-src \
    && rustup component add rustfmt clippy

# bpf-linker は公式の配布バイナリを使う（ソースからのビルドは非推奨とされている）
RUN curl -sSfL "https://github.com/aya-rs/bpf-linker/releases/latest/download/bpf-linker-$(uname -m)-unknown-linux-musl.tar.zst" \
        -o /tmp/bpf-linker.tar.zst \
    && tar --zstd -xpf /tmp/bpf-linker.tar.zst -C /usr/local/bin \
    && rm /tmp/bpf-linker.tar.zst && bpf-linker --version

# ログの転送（rsyslog）と SNMP（snmpd。snmp は確認用のクライアント）。後から足したので、別の層にしている
RUN apt-get update && apt-get install -y --no-install-recommends rsyslog snmpd snmp \
    && rm -rf /var/lib/apt/lists/*

# 管理画面の診断（traceroute）の確認用。後から足したので、別の層にしている
RUN apt-get update && apt-get install -y --no-install-recommends traceroute \
    && rm -rf /var/lib/apt/lists/*

ENV CARGO_TARGET_DIR=/target
WORKDIR /work
CMD ["sleep", "infinity"]
