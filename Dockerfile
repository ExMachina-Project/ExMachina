# EXMACHINA 多阶段构建：
#   1) node 阶段构建 WebUI（npm run build:webui 产物由网关静态托管）
#   2) rust 阶段编译 CLI + 网关（GNU 工具链）
#   3) 运行时镜像：仅二进制 + 静态资源 + 数据卷
# 部署语言：EXM_LANG=zh（默认）| en —— en 时指挥体提示词装载 exmachina-orchestrator.en.md

# 共享 crate 由 Cargo.toml 的 Git rev 和 Cargo.lock 固定；无需相邻源码或额外构建上下文。

# ---------- 1) WebUI ----------
FROM node:22-bookworm-slim AS webui-builder
WORKDIR /build
COPY package.json package-lock.json .npmrc ./
COPY webui/package.json ./webui/package.json
RUN npm ci --no-audit --no-fund
COPY webui/ ./webui/
COPY client/ ./client/
RUN npm run build:webui && cp -r webui/dist /build/dist

# ---------- 2) Rust 核心 ----------
FROM rust:1.92-bookworm AS rust-builder
WORKDIR /build
# 国内网络环境：rustup/cargo 走 rsproxy 镜像（static.rust-lang.org 在部分路由器 DNS 下超时）
ENV RUSTUP_DIST_SERVER=https://rsproxy.cn
ENV RUSTUP_UPDATE_ROOT=https://rsproxy.cn/rustup
# apt 源同样换国内（deb.debian.org 为 Fastly CDN，该网络下不可达）
RUN sed -i 's|deb.debian.org|mirrors.ustc.edu.cn|g' /etc/apt/sources.list.d/debian.sources
# libxdo-dev：enigo 键鼠控制链接 libxdo（dbus 已 vendored，无需系统包）
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config libxdo-dev git ca-certificates && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
# 只复制公共配置；不把开发者的 local.toml 路径覆盖带入镜像。
COPY .cargo/config.toml .cargo/config.toml
COPY crates ./crates
# vendor 的时区依赖（chrono-tz 等，路径依赖，必须随源码进构建上下文）
COPY third_party ./third_party
# Cargo 从 HTTPS 获取锁定的共享库提交；不可达即失败，不回落宿主源码或浮动分支。
# Registry 依赖使用官方 crates.io，不强制改写为额外的第三方下载镜像。
# 使用基础镜像已安装的版本，避免仓库的 stable 配置触发不确定的远程工具链更新。
RUN RUSTUP_TOOLCHAIN=1.92.0 cargo build --locked --release -j 1 -p exm-cli -p exm-gateway

# 导出真正的工具链二进制及相对 sysroot，不把依赖全局 RUSTUP_HOME 的 rustup
# 代理带入净化执行环境。仅 rust-workbench 消费此阶段；轻量镜像不增加工具链。
FROM rust-builder AS rust-toolchain-export
RUN toolchain_root="$(dirname "$(dirname "$(RUSTUP_TOOLCHAIN=1.92.0 rustup which rustc)")")" \
    && test -x "$toolchain_root/bin/cargo" \
    && cp -a "$toolchain_root" /opt/exm-rust

# ---------- 3) 编成数据（生成器需要 node；此处直接 COPY 源仓数据） ----------
FROM debian:bookworm-slim AS runtime
WORKDIR /app
# 运行时动态库：enigo/xcap 的 X11 栈（libxdo / X11 / xkbcommon；容器内无显示面，Computer Use 默认关闭，
# 但二进制加载即需这些 .so）+ CA 证书与 curl（健康检查）
# 命令面口径：终端白名单 AllowRule 允许的非开发工具链命令，镜像必须提供——否则审批流走完才失败，
# 浪费轮次与信任（审计实证：7 张审批单 failed 全为工具缺失）。开发工具链（node/cargo/go/gcc…）
# 属宿主机编码场景，不进镜像。
# apt 源换国内（deb.debian.org 为 Fastly CDN，该网络下不可达）
RUN sed -i 's|deb.debian.org|mirrors.ustc.edu.cn|g' /etc/apt/sources.list.d/debian.sources \
    && apt-get update && apt-get install -y --no-install-recommends \
      ca-certificates curl git libxdo3 libx11-6 libxcb1 libxext6 libxinerama1 libxtst6 libxkbcommon0 \
      python3 jq sqlite3 xxd \
      ffmpeg imagemagick iproute2 iputils-ping dnsutils tree file procps util-linux-extra \
      bsdextrautils bc unzip zip xz-utils openssh-client rsync util-linux \
    && rm -rf /var/lib/apt/lists/*
# 一键更新工具链:docker cli + compose 插件由 compose 从宿主机只读挂载(零构建期下载,版本与宿主引擎一致)
COPY --from=rust-builder /build/target/release/exm /usr/local/bin/exm
COPY --from=rust-builder /build/target/release/exmachina /usr/local/bin/exmachina
COPY --from=rust-builder /build/target/release/exm-gateway /usr/local/bin/exm-gateway
COPY --from=webui-builder /build/dist ./webui/dist
COPY entities ./entities
# 一键更新脚本:精简部署目录无 scripts/,网关回落 /app/scripts/apply-update.sh
COPY scripts/apply-update.sh ./scripts/apply-update.sh
RUN chmod +x ./scripts/apply-update.sh
# 执行身份约束专用用户(agent-exec-confinement):固定 uid 911、建主目录;
# 默认不启用(网关仍 root 跑,子进程降权由 security.execUser 显式开启)
RUN useradd -r -m -d /home/exm -u 911 exm 2>/dev/null || true
ENV EXM_LANG=zh
ENV RUST_LOG=info
# git 短哈希:runtime 阶段才注入(进程运行时读取)——若放 builder 阶段,每个 commit 都会作废整条 Rust 编译缓存
ARG GIT_HASH=dev
ENV EXM_GIT_HASH=${GIT_HASH}
EXPOSE 4173
# 让显式 execUser=exm 的浏览器/终端能在默认卷初次创建时写入
# `.exmachina`；部署者仍可按需把已有状态卷 chown 给实际执行身份。
RUN install -d -o exm -g exm \
      /app/.exmachina /workspace /workspace/.exmachina /workspace/plugins \
    && chown -R exm:exm /app/entities
VOLUME ["/app/.exmachina"]
CMD ["exm-gateway"]

# ---------- 4) 可选任务工作台（显式 --target workbench） ----------
# 不把 Node/Python 开发依赖塞进默认 runtime：默认 docker build 的最终
# stage 仍是下面的 lightweight-default，生产轻量镜像层级与行为保持不变。
# Node/npm 从已经锁定版本的 WebUI builder 复制，避免工作台依赖宿主机
# 或构建时临时安装另一套 Node；Python venv/pip 在容器内由 Debian 包提供。
FROM runtime AS workbench
RUN apt-get update && apt-get install -y --no-install-recommends \
      python3-venv python3-pip libstdc++6 \
      chromium fonts-noto-core fonts-noto-cjk fonts-noto-color-emoji \
    && rm -rf /var/lib/apt/lists/*
COPY --from=webui-builder /usr/local/bin/node /usr/local/bin/node
COPY --from=webui-builder /usr/local/bin/npm /usr/local/bin/npm
COPY --from=webui-builder /usr/local/bin/npx /usr/local/bin/npx
COPY --from=webui-builder /usr/local/lib/node_modules /usr/local/lib/node_modules
# Docker COPY 解引用了源镜像中的 npm/npx 符号链接；恢复官方相对路径，
# 否则启动器会以 /usr/local/bin 为相对基准而找不到 npm/lib/cli.js。
RUN ln -sf ../lib/node_modules/npm/bin/npm-cli.js /usr/local/bin/npm \
    && ln -sf ../lib/node_modules/npm/bin/npx-cli.js /usr/local/bin/npx
# 非特权执行身份的依赖缓存和用户级脚本目录；实际项目/venv 仍必须
# 位于批准的工作区内，缓存不与项目源码混用。
RUN install -d -o exm -g exm /home/exm/.cache/npm /home/exm/.cache/pip /home/exm/.local/bin
ENV EXM_WORKBENCH=1
ENV NPM_CONFIG_CACHE=/home/exm/.cache/npm
ENV PIP_CACHE_DIR=/home/exm/.cache/pip
ENV PATH=/home/exm/.local/bin:${PATH}
LABEL org.exmachina.workbench="node22-npm-python3-venv-pip-chromium-fonts"

# ---------- 5) 可选 Rust/编译工具扩展（显式 --target rust-workbench） ----------
# 只在需要 Rust/本地编译器时复制 toolchain，不把它隐式带入默认 runtime
# 或普通 workbench。cargo registry 不随层复制；无外部 registry 依赖的小项目
# 可用 --offline 完成构建/测试，外部依赖仍须显式安装并遵守网络/审批策略。
FROM workbench AS rust-workbench
RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential pkg-config libxdo-dev \
    && rm -rf /var/lib/apt/lists/*
COPY --from=rust-toolchain-export /opt/exm-rust /opt/exm-rust
RUN install -d -o exm -g exm /home/exm/.cargo
# ProcessPolicy 继续把 HOME/CARGO_HOME/RUSTUP_HOME 绑定到实际执行身份，
# 真实 cargo/rustc 从自身安装路径找 sysroot，不要求放宽环境净化或读取网关私有目录。
ENV PATH=/opt/exm-rust/bin:${PATH}
ENV EXM_RUST_WORKBENCH=1
ENV EXM_RUST_TOOLCHAIN=1.92-bookworm
LABEL org.exmachina.rust-workbench="rustc-cargo-1.92-bookworm-build-essential"

# ---------- 可选数据/文档扩展（显式 --target data-workbench） ----------
# 仅在此扩展安装文档解析/生成库；默认 runtime 和普通 workbench 不声明这些能力。
FROM workbench AS data-workbench
COPY scripts/workbench-data-requirements.txt /tmp/workbench-data-requirements.txt
RUN python3 -m venv /opt/exm-data-venv \
    && /opt/exm-data-venv/bin/python -m pip install --no-cache-dir --disable-pip-version-check \
      -r /tmp/workbench-data-requirements.txt
COPY scripts/workbench_document_validation.py /opt/exm-data-validation.py
ENV EXM_DATA_WORKBENCH=1
ENV PATH=/opt/exm-data-venv/bin:${PATH}
LABEL org.exmachina.data-workbench="pypdf-6.9.2-reportlab-5.0.1-python-docx-1.2.0-openpyxl-3.1.5"

# 保持无 --target 的默认构建为原有轻量运行镜像。
FROM runtime AS lightweight-default
