# EXMACHINA 生产部署指南（镜像模式）

本目录是「无源码」的生产部署模板：镜像从注册表拉取，部署目录只含编成数据与配置，与开发仓库完全隔离。

## 首次部署

```bash
# 1. 准备部署目录（本目录内容）
mkdir -p /opt/exmachina && cd /opt/exmachina
#    放入 docker-compose.yml、entities/（编成数据）、.env（密钥等环境变量）

# 2. 拉取镜像并启动
docker compose up -d

# 3. 验证
curl http://localhost:4173/api/version   # version + gitHash
```

`.env` 最小示例：

```ini
EXM_AUTH_KEY=<后台访问密钥>
# LLM 环境变量（可选——也可启动后在 WebUI「模型」页配置，二者等价）
# EXM_LLM_BASE_URL=https://<openai 兼容端点>
# EXM_LLM_API_KEY=<密钥>
# 可选:覆盖镜像源
# EXM_IMAGE=ghcr.io/exmachina-project/exmachina:latest
```

## QQ 通道的 napcat 伴随容器（可选）

需要 QQ 通道时,部署 NapCat 提供 OneBot 11 正向 WS 协议端。`docker-compose.yml`
内置了注释掉的 `napcat` 服务段（含 healthcheck）,按需启用:

1. 编辑 `docker-compose.yml`,取消 `napcat:` 整段注释;
2. `docker compose up -d` 拉起;
3. 浏览器开 `http://<主机>:6100`（NapCat WebUI）完成扫码登录;
4. 网关通道配置 `url: ws://napcat:3001`（同 compose 网络内直连;跨编排则用宿主映射口 `ws://<主机>:3002`）。

**healthcheck 口径**（假活防护）:探针探测协议端口 3001 本体——进程存活但协议
端口无响应的「假活」容器会在连续失败后被判 `unhealthy`（`docker ps` 可见）,
不必等网关侧事件自检才发现。网关侧自检另有细分:容器 unhealthy（协议端口无响应）
→ 指引重启容器;端口正常但账号未登录 → 指引扫码（无需重启）。

## 开启一键更新（可选）

默认模板不含 docker.sock 挂载（最小权限）。要使用 WebUI「一键更新」：

1. 编辑 `docker-compose.yml`，取消 `docker.sock` 与 `docker cli` 两段挂载的注释；
2. `docker compose up -d` 重建容器；
3. WebUI 设置页 → 版本 → 检查更新 / 一键更新。

更新流程：`compose pull` → 一次性辅助容器 `compose up -d --force-recreate`（独立于网关容器生命周期，避免 compose 客户端随旧容器被杀）。进度与阶段见设置页（pulling → recreating → done/failed）。

> 安全提示：挂载 docker.sock 等于授予容器宿主 root 等价权限。仅在信任边界内开启，并保持 `EXM_AUTH_KEY` 强随机。

### 私有镜像仓库（私有 ghcr 包 / 自建 registry）

镜像不是公开可匿名拉取时，`compose pull` 需要凭据。凭据只放部署目录，**不进镜像、不进仓库**：

```bash
# 在部署目录（与 docker-compose.yml 同级）
mkdir -p .docker
docker login ghcr.io -u <用户名>     # 输入带 read:packages 的 token
cp ~/.docker/config.json .docker/config.json
chmod 600 .docker/config.json
```

一键更新脚本（`scripts/apply-update.sh`）检测到 `/host/.docker/config.json` 会自动复制到容器内
临时 `DOCKER_CONFIG` 再 `compose pull`；无该文件时按匿名拉取处理（公开镜像）。
`.docker/config.json` 已在仓库 `.gitignore` 中，不会被提交。

### 本地构建回退（拉不动注册表时）

网络受限（注册表大层被重置 / 私有环境）时，在任一有源码的机器本地构建镜像再切 `.env`：

```bash
# 1. 在源码仓库构建（GIT_HASH 带进 /api/version 便于核对）
docker build --build-arg GIT_HASH=<commit> -t exmachina:<commit> .

# 2. 部署目录 .env 切换镜像源
#    EXM_IMAGE=exmachina:<commit>

# 3. 借道一次性辅助容器 recreate（不能在容器内直接 up -d——compose 客户端
#    会随旧容器一起被杀，recreate 做一半；辅助容器独立于其生命周期）
docker run --rm \
  -v /var/run/docker.sock:/var/run/docker.sock \
  -v <部署目录绝对路径>:<同绝对路径> -w <同绝对路径> \
  docker:27.5.1-cli compose -p exmachina up -d --force-recreate --no-deps exmachina

# 4. 验证
curl http://localhost:4173/api/version   # gitHash 应为 <commit>
```

### 可选任务工作台镜像

源码构建只需本仓库。`exm-agent-core` 由 Cargo 通过 HTTPS 获取根 `Cargo.toml` 指定的
ExM-Core 固定提交，`Cargo.lock` 锁定同一来源；无需相邻目录或额外 `--build-context`。
镜像只复制公共 Cargo 配置，不使用开发者的 `.cargo/local.toml`；网络或固定提交不可用时
构建失败，不回落宿主源码、浮动分支或未知远程镜像，运行镜像不依赖共享库源码目录。
部署未提交工作区时，镜像标签及 `GIT_HASH` 应包含工作区内容摘要，不能冒称纯提交版本。

默认 `docker build .` 仍生成轻量运行镜像；需要在容器内执行 Node/npm
项目任务、创建 Python venv 安装 pip 依赖或运行 headless Chromium 时，必须显式选择
`workbench` 目标。该目标把 Node 22/npm、Python venv/pip、Chromium 和 Noto 字体放入镜像，
不依赖宿主机工具，
并预置 `exm` 执行身份的 npm/pip 用户缓存目录：

```bash
GIT_HASH=$(git rev-parse --short HEAD)
docker build --target workbench \
  --build-arg "GIT_HASH=$GIT_HASH" \
  -t "exmachina-workbench:$GIT_HASH" .

# 直接运行时也必须固定执行身份、工作区和状态/项目边界；不要挂载生产状态、
# 源码根目录或 docker.sock。更完整的缓存与 entities 配置见下方 compose 文件。
docker run --rm --name exmachina-workbench \
  --user 911:911 --workdir /workspace \
  -e EXM_WORKSPACE_ROOT=/workspace -e HOME=/home/exm \
  -p 4173:4173 \
  -v exmachina-workbench-state:/app/.exmachina \
  -v exmachina-workbench-state:/workspace/.exmachina \
  -v exmachina-workbench-project:/workspace \
  "exmachina-workbench:$GIT_HASH"
```

容器内可用 `node --version`、`npm --version`、`python3 -m venv`
和 `python3 -m pip` 验证工作台工具链。浏览器验收应实际运行类似下面的
loopback/data URL 截图命令并回读 PNG，而不是只检查 `/usr/bin/chromium`：

```bash
docker run --rm --user 911:911 --env HOME=/home/exm \
  exmachina-workbench:"$GIT_HASH" sh -eu -c \
  'chromium --headless=new --no-sandbox --disable-dev-shm-usage \
    --user-data-dir=/home/exm/browser-profile \
    --screenshot=/home/exm/browser-shot.png --window-size=800,600 \
    "data:text/html,<h1>workbench</h1>" && test -s /home/exm/browser-shot.png'
```

这些只是环境/启动检查，不等于项目
构建或浏览器任务已经验收。依赖安装仍遵守 Agent 的工作区、网络和审批策略，
空间或权限不足时应报告受阻，不回落到宿主工具。

工作台运行配置使用独立的 `deploy/docker-compose.workbench.yml`。它只创建
`exmachina-workbench-*` 命名卷：项目、状态、entities、npm/pip/Cargo 缓存分离，
容器以镜像内 uid 911 运行，工作区固定为 `/workspace`。它不挂载生产 `.exmachina`、
仓库源码、宿主 Docker socket 或宿主工具：

```bash
EXM_WORKBENCH_IMAGE=exmachina-workbench:"$GIT_HASH" \
  docker compose -f deploy/docker-compose.workbench.yml up -d
# 工作台入口：http://localhost:4175
docker compose -f deploy/docker-compose.workbench.yml down
```

重建容器只应复用这些显式命名卷；不要把 `./`、`/var/run/docker.sock` 或生产状态卷
添加到该文件。Rust 扩展镜像可复用同一编排文件，只需将
`EXM_WORKBENCH_IMAGE` 指向 `rust-workbench` 镜像。

需要 Rust/cargo 或 C 编译工具时，再显式选择 `rust-workbench` 扩展目标；它额外包含
锁定的 Rust 1.92 toolchain、gcc/make/pkg-config，并通过 `EXM_RUST_TOOLCHAIN`
和镜像 label 暴露版本。普通 `workbench` 和默认轻量镜像不包含这些扩展能力，
能力查询应如实报告 `rustc`/`cargo` 缺口：

```bash
docker build --target rust-workbench \
  --build-arg GIT_HASH="$GIT_HASH" \
  -t exmachina-rust-workbench:"$GIT_HASH" .
```

无外部 registry 依赖的小项目可在该容器内用 `cargo test --offline` 验证；
未选择扩展或空间不足时不得回落到宿主编译器。

### 确定性代码与开发服务容器验收

以下入口使用本地脚本化 provider 驱动真实网关/Core 工具，不调用生产模型，不代表 MiniMax 真实模型验收通过。
应显式选用当前源码构建的镜像；旧镜像缺少当前协议字段时验收失败，不降低断言或回落到宿主执行：

```bash
python3 -B scripts/workbench_source.py --project .
python3 -B scripts/workbench_code_acceptance.py \
  --image "exmachina-workbench:$GIT_HASH" --language node
python3 -B scripts/workbench_code_acceptance.py \
  --image "exmachina-rust-workbench:$GIT_HASH" --language rust
python3 -B scripts/workbench_service_acceptance.py \
  --image "exmachina-workbench:$GIT_HASH"
python3 -B scripts/workbench_document_acceptance.py \
  --image "exmachina-data-workbench:$GIT_HASH" \
  --without-dependencies-image "exmachina-workbench:$GIT_HASH"
```

- `--project .` 只读核验公共清单中的完整 Git `rev` 与锁项一致，输出版本、地址和提交；不下载源码、不编译，也不冒称远端可达或构建成功。真正获取由 Docker 内的 `cargo build --locked` 完成，任何获取失败仍使门禁失败。
- GitHub runner 与本地正式构建读取同一提交，不要求上传本机相邻目录，也不需要个人 SSH 凭据；不切换 runner、不把本机结果记为远端 CI 通过。可选 `--source /绝对路径/ExM-Core` 只供本地联调源码摘要诊断，不改变镜像输入或证明正式构建已使用这份源码。
- 代码入口验证既有测试实际失败、Agent `read`/`patch`、真实构建/测试通过、生成产物及 Git 差异，核对 HEAD/index 不变。Node 与 Rust 独立报告；缺 Rust 镜像不能算作整项通过。
- 服务入口分别验证数字 UID、具名用户和缺失用户；有效身份下覆盖前台、后台、审批回放的 UID/GID、HOME/cwd 和环境净化，实际读取 HTTP 内容、回收 stdout/stderr，并拒绝跨会话/项目 poll/kill。停止或到期后必须关闭三层进程树及监听端口。
- 服务重建验收只复制该次合成项目和状态的有界快照，强制停止并移除原容器，再新建容器回读 `interrupted`/`unknown`、保留输出及核验提示，断言原命令没有重放；不使用生产状态或宿主挂载。
- 文档入口核对镜像内验证脚本摘要和固定依赖版本，实际生成、提取并回读 PDF/DOCX/XLSX；基础镜像必须明确报告缺依赖且不产生夹具。正反例任一不符均失败，不以缺依赖的非零退出冒充正例通过。
- 入口先执行 `scripts/agent-acceptance.json` 的资源预检。验收容器断网、只读根文件系统、非 root、移除 capabilities、限制 CPU/内存/进程与 tmpfs；oracle 固化于派生镜像的只读 `/opt`，不向宿主发布端口。脚本只清理自己创建的容器和临时镜像标签。
- JSON 结果、Git patch 和日志写入 `/tmp/opencode/workbench-code-*`、`/tmp/opencode/workbench-service-*` 或 `/tmp/opencode/workbench-document-*`，不进入 Git。任一断言、依赖、时限或清理失败均以非零状态退出，不静默跳过。

### 可选数据/文档依赖层

PDF 和 Office 文档依赖不包含在默认轻量镜像或普通 `workbench` 中。需要这些格式时显式构建
`data-workbench`；该目标继承 `workbench`，并在独立 `/opt/exm-data-venv` 中安装以下固定版本：

- PDF：`pypdf==6.9.2` 提取文本，`reportlab==5.0.1` 生成 PDF；固定其支持库 `pillow==13.0.0`、`charset-normalizer==3.5.3`。
- DOCX：`python-docx==1.2.0` 生成并读取文档段落，固定 `lxml==6.2.0` 和 `typing_extensions==4.16.0`。
- XLSX：`openpyxl==3.1.5` 生成并读取工作表单元格，固定 `et-xmlfile==2.0.0`。

这只声明上述库支持的小型文本/表格读写，不代表 OCR、PDF 页面布局保真、宏、公式计算或全部 Office 特性支持。其他镜像没有这些库时，这些格式不可用，不应报告为已就绪。

```bash
GIT_HASH=$(git rev-parse --short HEAD)
docker build --target data-workbench \
  --build-arg "GIT_HASH=$GIT_HASH" \
  -t "exmachina-data-workbench:$GIT_HASH" .

# 夹具在容器内临时生成、提取/回读并清理；关闭网络与根文件系统写入。
docker run --rm --network=none --read-only --user 911:911 \
  --tmpfs /tmp:rw,nosuid,nodev,size=64m,mode=1777 \
  "exmachina-data-workbench:$GIT_HASH" \
  python /opt/exm-data-validation.py
```

验证器会逐项实际生成并回读 PDF、DOCX、XLSX 夹具；任一 Python 包缺失或内容不符即以失败退出，不会把跳过当作通过。依赖清单位于 `scripts/workbench-data-requirements.txt`，验证器位于 `scripts/workbench_document_validation.py`。

> 注意 `-p exmachina`（项目名）与「部署目录挂**宿主原始绝对路径**」两处不能省：
> 省略 `-p` 会让 compose 按挂载目录名起项目、误建新卷；挂到 `/host` 之类非原始路径
> 则 compose 里的相对挂载（`./entities` 等）会解析到错误位置。

## 从源码部署迁移到镜像部署

原有「仓库根 compose 直接跑」的部署迁移步骤：

```bash
# 1. 停旧栈(数据在命名卷,不丢)
cd /path/to/ExMachina && docker compose down

# 2. 新部署目录:拷贝编成数据与配置
mkdir -p /opt/exmachina && cd /opt/exmachina
cp /path/to/ExMachina/deploy/docker-compose.yml .
cp -r /path/to/ExMachina/entities .
# .env 若在旧目录,一并拷贝

# 3. 卷迁移:当前仓库根开发栈使用项目名 exmachina-dev
#    Docker 卷名为 exmachina-dev_exmachina-dev-state / exmachina-dev_exmachina-dev-plugins
docker volume ls | grep exmachina

# 4. 启动(镜像模式)
docker compose up -d
```

如需沿用旧命名卷，在 `volumes:` 顶层段声明：

```yaml
volumes:
  exmachina-state:
    external: true
    name: exmachina-dev_exmachina-dev-state
  exmachina-plugins:
    external: true
    name: exmachina-dev_exmachina-dev-plugins
```

## 与开发仓库隔离

- 开发仓库根的 `docker-compose.yml` 是**开发栈**（build 源码、项目名 `exmachina-dev`、端口 4174）；
- 本目录是**生产栈**（拉镜像、项目名 `exmachina`、端口 4173）；
- 两者项目名/容器名/卷名互不冲突，可同机共存。

## 执行能力诊断

- `exm doctor` 和网关 `GET /api/selfcheck` 提供环境诊断；`GET /api/capabilities` 还可按当前 HTTP 身份、会话及项目查看工具授权和 `taskEnvironment`。
- 快照按配置的终端执行身份检查项目访问和依赖路径。`detected` 仅表示程序文件被发现，`unverified` 表示尚未执行功能验收；查询不会启动浏览器/插件、安装依赖、写探针文件或发出审批。
- 轻量镜像缺少某个开发运行时会报告对应缺口，但不隐藏 terminal 工具本身。需要 Node、Python、浏览器或编译工具时，应选择包含该依赖的明确工作台镜像；不得依赖宿主机偶然安装的软件。
- 只读快照不证明 build/test、浏览器会话或操作系统隔离已成功。此类结论须由单独、明确授权的验收任务实际验证；能力缺口不会静默回退到网关身份或宿主权限。
