# deploy-installer 维护者手册

发布 npm、打包 OSS、Linux CUDA 部署。Mac 日常用户请看 [mac-mini-quickstart.md](./mac-mini-quickstart.md)。

**当前 npm**：`npm view @nuwax-ai/deploy-installer dist-tags` 查最新（2026-09-14 起 `@latest` = 0.2.28+）。

> **包名迁移记录（0.2.28 起）**：`nuwax-deploy-installer` → `@nuwax-ai/deploy-installer`（统一公司 npm 机构 scope）。旧名包停在 0.2.27 不再更新；publish job 每次发布会对旧名包自动执行 `npm deprecate`（幂等）。bin 命令不变；用户迁移须**先卸旧名再装新名**（npm 9 两名共存时装新名假成功）。

---

## 1. npm 包结构

| 项目 | 值 |
|------|-----|
| npm 包名 | `@nuwax-ai/deploy-installer` |
| CLI | `deploy-installer` |
| Rust crate | `deploy-installer` |

```
npm/deploy-installer/
├── bin/deploy-installer.js      # Node 垫片 → vendor/<platform>/deploy-installer
└── vendor/
    ├── darwin-arm64/            # Mac 三件套 + voice-cli dylib（@loader_path/@rpath）
    │   ├── deploy-installer
    │   ├── document-parser
    │   ├── voice-cli
    │   ├── libsherpa-onnx-c-api.dylib
    │   └── libonnxruntime*.dylib
    ├── linux-x64/               # Linux 三件套 + voice-cli .so（RPATH=$ORIGIN，已 strip）
    │   ├── deploy-installer
    │   ├── document-parser
    │   ├── voice-cli
    │   ├── libsherpa-onnx-c-api.so
    │   ├── libsherpa-onnx-cxx-api.so
    │   └── libonnxruntime.so
    ├── windows-x64/             # Windows 切片（.exe；voice-cli 尝试构建，失败降级两件套）
    │   ├── deploy-installer.exe
    │   ├── document-parser.exe
    │   └── voice-cli.exe + *.dll（若构建成功）
    └── templates/
        ├── manifest.json        # OSS 可选资源 URL + assetVersion
        ├── document-parser/
        └── voice-cli/
```

垫片注入环境变量：

| 变量 | 含义 |
|------|------|
| `NUWAX_DEPLOY_ROOT` | `vendor/` 根目录 |
| `NUWAX_DEPLOY_VERSION` | npm 包版本（如 `0.2.3-beta.3`） |

---

## 2. `manifest.json` 与 `assetVersion`

OSS 大文件 URL 模板在 `vendor/templates/manifest.json`（`assetVersion` 以文件实际值为准，随发版演进）：

```json
{
  "version": "0.2.9-beta.N",
  "assetVersion": "0.2.9",
  "optionalAssets": {
    "venv": { "darwin-arm64": ".../venv-macos-arm64-{version}.tar.gz" },
    "whisperLargeV3": { "darwin-arm64": ".../whisper-ggml-large-v3-{version}.tar.gz" },
    "whisperAll": { "darwin-arm64": ".../whisper-ggml-all-{version}.tar.gz" },
    "voiceCliCuda": { "linux-x64": ".../voice-cli-cuda-linux-x64-{version}.tar.gz" }
  }
}
```

| 字段 | 作用 |
|------|------|
| `version` | 随 npm 包版本更新（assemble / CI 写入） |
| `assetVersion` | **OSS 文件名**中的 `{version}` 占位符（以 manifest 实际值为准） |
| `optionalAssets` | 各平台 URL 模板 |

**规则**：

- beta 发版（`0.2.9-beta.N`）**不必**每次重传 OSS；保持 `assetVersion: "0.2.9"` 即可复用已有包。
- 上传了新版 OSS（如 `venv-macos-arm64-0.2.10.tar.gz`）后，在仓库里 **手动 bump `assetVersion`** 再发 npm；
  **配套动作**：voice-cli 的 whisper/CUDA 资产也要在 OSS 服务端复制（`copy_object`）到新版本命名，
  否则 `{version}` 替换后 URL 指向不存在的对象（0.2.9 发布时已把 whisper-large-v3/CUDA 从 0.2.1 复制过来）。
- venv 重打包：`scripts/ci/pack-document-parser-venv-macos-arm64.sh <版本>`（relocatable + python3.12 +
  mineru 固定版），上传后跑 `scripts/ci/verify-oss-venv-url.sh <url>` 验证。
- `assemble-deploy-installer.sh` 只更新 `version`；**不会覆盖**已有 `assetVersion`（缺失时才用 `VERSION` 去掉 prerelease 自动填）。

代码侧：`deploy_asset_version()` 优先读 `assetVersion`，无则回退到 npm 版本去掉 `-beta` 后缀。

---

## 3. 发布流程（先 beta → Mac 验证 → 正式 latest）

Workflow：[`.github/workflows/deploy-installer-release.yml`](../../../.github/workflows/deploy-installer-release.yml)

三段式：`resolve`（版本/渠道守卫）→ `build` 矩阵（`macos-14` → darwin-arm64、
`ubuntu-22.04` → linux-x64、`windows-latest` → windows-x64[voice-cli 失败自动降级两件套]，各自构建 + 原生 smoke + 上传切片 artifact）→
`publish`（合并切片 → 戳版本 → 校验双平台齐全 → `npm publish` → 记录 tarball 体积）。

Linux 构建依赖（ubuntu job 内 apt 安装）：`libclang-dev clang cmake`（whisper-rs
bindgen / sherpa-onnx -sys）+ X11/GL 组合（满足 doctor 的 syslibs 预检）。
Linux 切片 glibc 下限 = ubuntu-22.04 的 2.35；用户侧缺库时 doctor/setup 会 fail-fast
并给出 dnf/apt 安装命令。

| 阶段 | Git tag 示例 | npm version | dist-tag | 用户安装 |
|------|--------------|-------------|----------|----------|
| Beta | `deploy-v0.2.3-beta.3` | `0.2.3-beta.3` | `@beta` | `npm i -g @nuwax-ai/deploy-installer@beta` |
| 正式 | `deploy-v0.2.3` | `0.2.3` | `@latest` | `npm i -g @nuwax-ai/deploy-installer` |

**Tag 规则**：

- 必须以 `deploy-v` 开头（避免触发 cargo-dist 的 `Release` workflow）
- beta 必须带 `-beta.N`；正式只能是 `X.Y.Z`
- **不要用** `v0.2.3` 这类 tag 发本包

### 发 beta（推荐：打 tag 触发 CI）

```bash
git status && git push origin HEAD
git tag -a deploy-v0.2.3-beta.4 -m "@nuwax-ai/deploy-installer 0.2.3-beta.4"
git push origin deploy-v0.2.3-beta.4
```

CI 自动：更新 workspace 版本 → 双平台构建（各 job 内原生 smoke）→ 合并切片 → `npm publish --tag beta`。

> **0.2.34 发布经验**（2026-11-04 实测）：
> - **beta 包 npm 侧验证不必等 Mac Mini**：本机隔离 prefix
>   （`npm install @nuwax-ai/deploy-installer@beta` 到临时目录，跑 `vendor/<platform>/` 里的
>   二进制）+ Linux/Windows 真机跑切片二进制即可覆盖三平台；Mac Mini 留给正式版前的最终确认
> - **GPU bundle 要先传 OSS 再发 npm**：CI 只构建 npm 内嵌的 CPU 三件套；CUDA/Vulkan bundle
>   需在编译机手动构建上传（§4 配方），否则安装器自动降级 CPU（不报错）
> - **manifest 版本策略**：内容未变的大资产（venv ~10GB / whisper ggml）可把 URL 里的
>   `{version}` 替换为字面旧版本，省一次重传；`nuwax-ossutil` 无服务端 copy 接口
> - **CI Windows job 现在能构建 voice-cli 了**：0.2.34 起 windows-x64 切片是完整三件套
>   （此前长期降级为两件套——`whisper-rs` 的 bindgen 在 runner 上需要 libclang，CI 镜像已带）
> - npm registry 传播有延迟（publish 成功后 `npm view dist-tags` 可能仍显示旧值，等 1-2 分钟）

### Mac Mini 验证清单

```bash
npm install -g @nuwax-ai/deploy-installer@beta
deploy-installer --version    # 期望 0.2.3-beta.N
deploy-installer doctor       # 安装账号须已桌面登录（gui/<uid>）

deploy-installer voice-cli install
curl -fsS http://127.0.0.1:8077/health

export OSS_ACCESS_KEY_ID=... OSS_ACCESS_KEY_SECRET=...
deploy-installer document-parser install
curl -fsS http://127.0.0.1:8087/health
```

注意：

- **≥ `0.2.3-beta.3`** 才包含 `assetVersion` 修复；更早 beta 可能 OSS 404。
- LaunchAgent 需要**执行 install 的用户**在本机 GUI 登录，不能仅靠 SSH（见 [mac-mini-quickstart.md](./mac-mini-quickstart.md)）。

### 发正式

beta 在 Mac Mini 全流程测通后：

```bash
git tag -a deploy-v0.2.3 -m "@nuwax-ai/deploy-installer 0.2.3"
git push origin deploy-v0.2.3
```

### 手动触发 Actions（workflow_dispatch）

GitHub → **Deploy Installer Release** → Run workflow：

| version | channel |
|---------|---------|
| `0.2.3-beta.4` | `beta` |
| `0.2.3` | `latest` |

channel 与 version 形状不匹配时 CI 会直接失败。

### 本地组装（不经 CI）

```bash
bash scripts/ci/assemble-deploy-installer.sh 0.2.3-beta.4 aarch64-apple-darwin
bash scripts/ci/smoke-deploy-installer.sh /tmp/doc-parser-smoke
bash scripts/ci/publish-deploy-installer.sh 0.2.3-beta.4          # assemble + smoke + npm pack
# 发布：NPM_TOKEN=*** bash scripts/ci/publish-deploy-installer.sh 0.2.3-beta.4 --publish
```

```bash
npm view @nuwax-ai/deploy-installer dist-tags
```

---

## 4. OSS 可选资源

大文件不进 npm。打包脚本里的版本号应使用 **`assetVersion`**（以 manifest 实际值为准），不是 npm beta 号。

### Mac（一期）

| manifest 键 | OSS 文件（`{version}` = `assetVersion`） | 用途 |
|-------------|-------------------------------------------|------|
| `venv.darwin-arm64` | `v{version}/venv-macos-arm64-{version}.tar.gz` | document-parser Python 环境 |
| `whisperLargeV3.darwin-arm64` | `v{version}/whisper-ggml-large-v3-{version}.tar.gz` | voice-cli 默认模型 |
| `whisperAll.darwin-arm64` | `v{version}/whisper-ggml-all-{version}.tar.gz` | 全档模型 |

公开 URL 前缀（**0.2.13 起按版本号目录组织**——控制台按版本分组、清理旧版本
直接删 `v*/` 前缀；`v0.2.13/` 之前的历史资产平铺在服务目录根下，保留不删，
老 npm 包的平铺 URL 仍有效）：

```
https://nuwa-packages.oss-rg-china-mainland.aliyuncs.com/uploads/document-parser/v{version}/
https://nuwa-packages.oss-rg-china-mainland.aliyuncs.com/uploads/voice-cli/v{version}/
```

#### 打包 venv（Mac 上执行）

```bash
bash scripts/ci/pack-document-parser-venv-macos-arm64.sh 0.2.13
# 上传: oss://nuwa-packages/uploads/document-parser/v0.2.13/venv-macos-arm64-0.2.13.tar.gz
bash scripts/ci/verify-oss-venv-url.sh --extract \
  https://nuwa-packages.oss-rg-china-mainland.aliyuncs.com/uploads/document-parser/v0.2.13/venv-macos-arm64-0.2.13.tar.gz
```

上传新 venv 后：改 `manifest.json` 的 `assetVersion` → 发 npm beta 验证。

#### 打包 Whisper ggml

```bash
bash scripts/ci/pack-voice-cli-whisper-ggml.sh 0.2.13          # 默认 large-v3
bash scripts/ci/pack-voice-cli-whisper-ggml.sh --all 0.2.13    # 全档
# 上传: oss://nuwa-packages/uploads/voice-cli/v0.2.13/whisper-ggml-large-v3-0.2.13.tar.gz
bash scripts/ci/verify-oss-whisper-url.sh \
  https://nuwa-packages.oss-rg-china-mainland.aliyuncs.com/uploads/voice-cli/v0.2.13/whisper-ggml-large-v3-0.2.13.tar.gz
```

#### 打包 SenseVoice 模型（可选，`--sensevoice`）

SenseVoice 走 sherpa-onnx 通道（默认编译即含，无需 cargo feature），模型是**平台无关纯文件**——
与 `mineruModels` 同款：**URL 不带 `{version}`**（模型版本独立于包版本，不必每次发版重传）。

| manifest 键 | OSS 文件 | 说明 |
|-------------|----------|------|
| `sensevoiceModels.*`（三平台同 URL） | `models/sensevoice-models.tar.gz` | `models/sensevoice/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17/`：`model.int8.onnx` 228M + `tokens.txt`，**~160MB 压缩包** |

```bash
# 打包（默认只打 int8 228M；--with-fp32 另带 894M fp32；--local-dir 复用本地已拉好的模型免 1GB 下载）
bash scripts/ci/pack-voice-cli-sensevoice-models.sh --local-dir /path/to/models/sensevoice
# 上传: oss://nuwa-packages/uploads/voice-cli/models/sensevoice-models.tar.gz
bash scripts/ci/verify-oss-sensevoice-url.sh \
  https://nuwa-packages.oss-rg-china-mainland.aliyuncs.com/uploads/voice-cli/models/sensevoice-models.tar.gz
```

manifest 模板已带 `sensevoiceModels` 键（`npm/deploy-installer/vendor/templates/manifest.json`，
指向上方 public URL）——**已上传**（2026-11-03，`nuwax-ossutil upload` 严格模式，CRC64
`7203345292179577587`，160306092 B，回执 `dist/voice-cli/models/sensevoice-upload-report.json`）。
重新打包上传时用 `--forbid-overwrite`：同名对象会被 OSS 拒绝（`FileAlreadyExists`），
避免误覆盖线上资产。
用户侧：`deploy-installer voice-cli install --sensevoice` → 装完在 `config.yml` 设
`whisper.engine.backend: sensevoice`（默认 `whisper` 不变）。

> 打包布局必须是**顶层 `models/`**（与 whisper-ggml 包同款约定：安装器解压到 install_dir），
> verify 脚本会校验这一点。

### Linux CUDA / tensa GPU（GPU 档 = 全集 bundle）

| manifest 键 | OSS 文件 | 说明 |
|-------------|----------|------|
| `voiceCliCuda.linux-x64` | `v{version}/voice-cli-cuda-linux-x64-{version}.tar.gz` | binary（whisper ggml-cuda 静态链入 **+ tensa CUDA 后端**：Cohere Transcribe 2 STT / VoxCPM2 / IndexTTS-2.5 TTS）+ libsherpa CPU `.so` ×2 + onnxruntime GPU providers `.so` ×2，~400MB |

> **GPU 档即 tensa 全集**（方案 A，不新增档位）：GPU 构建下 voice-cli 的 STT / 流式 / TTS 三个后端默认即
> tensa；tensa 模型未就绪时加载期**自动回退** whisper / sherpa（启动日志给出 `voice-cli model download
> tensa-*` 提示），故对未下载 tensa 模型的用户行为与旧 cuda 档一致。tensa CUDA 运行时只需 NVIDIA 驱动
> 自带 `libnvrtc.so`（≥ 12.x；`deploy-installer doctor` 的 `tensa env` 行会探测），**不需要 cudnn**。
> macOS 内嵌二进制（`darwin-arm64`）由 CI 默认 `VOICE_CLI_FEATURES=tensa` 构建（Metal），同样自动回退。
> 详见 `crates/voice-cli/docs/TENSA.md`。

**构建配方**（编译机 192.168.32.226：GTX 1080 Ti + CUDA 12.6 toolkit + driver 580——有真卡可本机实测 GPU 推理；编译期无需 N 卡可用任意带 nvcc 的 Linux x86_64）：

```bash
# 一次性依赖：CUDA toolkit（/usr/local/cuda，apt nvidia-cuda-toolkit 或官方 runfile）
# 注意 cuDNN 非必需（编译期）：whisper-cuda 只用 cublas；sherpa-onnx 引擎
# （sensevoice/fireredasr2/funasrnano/qwen3asr）的 GPU providers 仅运行时需要
export PATH="$HOME/.cargo/bin:/usr/local/cuda/bin:$PATH" CUDA_PATH=/usr/local/cuda
# 架构 61=1080Ti/75=20系/80=A6000/86=30系/89=4090（4090 实测须真机；sm_89 与 61 同链路）
# tensa-cuda：tensa GPU 后端（NVRTC 运行时编译 kernel，编译期无需 CUDA SDK；SM80+ 推荐，A6000=SM86）
RUSTFLAGS="-C link-arg=-Wl,-rpath,\$ORIGIN" \
  GGML_NATIVE=OFF \
  CMAKE_CUDA_ARCHITECTURES="61;75;80;86;89" \
  cargo build --release -p voice-cli --features cuda,tensa-cuda
# 验证（必做）
readelf -d target/release/voice-cli | grep RUNPATH   # 应含 $ORIGIN
# GPU 实测（编译机有卡时）：临时目录放 binary+so+config（独立端口）→ server run →
# transcribe → 日志应出现 ggml_cuda_init: found 1 CUDA devices（whisper 路径）
#           以及 tensa GPU backend ready / tensa ASR engine ready（tensa 默认路径；需先
#           voice-cli model download tensa-cohere，否则启动日志提示已自动回退 whisper）
# providers_cuda/shared 两枚 .so 来自 sherpa-onnx CUDA 预编译包（SHERPA_ONNX_LIB_DIR），
# 供全部 sherpa-onnx 引擎（含 sensevoice）走 GPU；详见 crates/voice-cli/deploy/README.md
#
# ⚠️ sherpa CUDA EP 的运行时版本要求（1.13.8 / onnxruntime 1.28.2 实测）：需要 CUDA 12.9 的
#   libcudart（`cudaLibraryGetKernel` 符号）+ cuDNN 9。只有 CUDA 12.6 toolkit 的机器上，设置
#   provider: cuda（tts.engine.provider 或 whisper.engine.sherpa.provider）会在加载时 abort：
#   `undefined symbol: cudaLibraryGetKernel, version libcudart.so.12` / cuDNN 初始化失败。
#   补法：pip 下载 nvidia-cuda-runtime-cu12(12.9)+nvidia-cudnn-cu12(9) 的 lib 目录并经
#   LD_LIBRARY_PATH（或部署参数 --cuda-lib-dir / --cudnn-lib-dir）提供。只用 whisper-cuda（cublas）
#   和 tensa（libnvrtc）不需要升级：12.6 toolkit 实测通过。
# 2026-12-15 RTX 3090(driver 595 + CUDA 12.6 toolkit) 实测：本组合 release 构建 8m19s；staging
# （binary+4 so）启动出现 tensa GPU backend ready，集成脚本 16/16；whisper large-v3 `engine=whisper`
# 日志 `ggml_cuda_init: found 1 CUDA devices` + CUDA0、4s；Kokoro `provider: cuda` 补 12.9 runtime+cuDNN9
# 后 24kHz/4.22s、热请求 0.86s（未补时进程 abort）。
```

打包/上传/校验（staging 目录需收齐 voice-cli + 4×`.so`）：

```bash
# staging: dist/voice-cli/v{V}/linux-x64-cuda/{voice-cli,libsherpa-onnx-c-api.so,
#          libonnxruntime.so,libonnxruntime_providers_cuda.so,libonnxruntime_providers_shared.so}
bash scripts/ci/pack-voice-cli-cuda-linux-x64.sh 0.2.26
# 上传: oss://nuwa-packages/uploads/voice-cli/v0.2.26/voice-cli-cuda-linux-x64-0.2.26.tar.gz
bash scripts/ci/verify-oss-voice-cli-cuda-url.sh \
  https://nuwa-packages.oss-rg-china-mainland.aliyuncs.com/uploads/voice-cli/v0.2.26/voice-cli-cuda-linux-x64-0.2.26.tar.gz
```

Linux 用户安装（whisper 模型三平台同 URL 自动下载，见 manifest `whisperLargeV3` / `whisperAll` 键）：

```bash
deploy-installer voice-cli install --install-dir ~/voice-cli
# 可选: --cuda-lib-dir /usr/local/cuda/lib64 --cudnn-lib-dir <path>
```

### Linux Vulkan（三期）

| manifest 键 | OSS 文件 | 说明 |
|-------------|----------|------|
| `voiceCliVulkan.linux-x64` | `v{version}/voice-cli-vulkan-linux-x64-{version}.tar.gz` | binary（ggml-vulkan 静态链入）+ 2× CPU `.so` + `.voice-cli-vulkan` marker，~60MB |
| `mineruModels.*` | `models/mineru-pipeline-models-pdf-extract-kit-1.0.tar.gz` | PDF-Extract-Kit-1.0 模型缓存（999MB，**平台无关三键同 URL**；解压到 `~/.cache`；URL 无 {version}——模型版本独立于包版本）。来源：任一机器 `tar czf -C ~/.cache modelscope` 打包上传 |

**三档自动检测**（`assets.rs::resolve_linux_tier`，顺序即优先级）：
显式 `--use-oss-cuda`/`--use-oss-vulkan` → 双 skip（强制 CPU）→ 已装档位幂等保留 →
预检（NVIDIA+libcublas → CUDA；Vulkan 探针 → Vulkan；否则 CPU + WARN 回退）。

- **Vulkan GPU 探针**：隐藏子命令 `__probe-vulkan`（ash 标准绑定，零扩展
  instance → 枚举设备 → deviceType 驱动自报，llvmpipe 软件渲染如实报 CPU 型）；
  父进程自 reexec 子进程 + 10s 超时——坏驱动 segfault/死等只影响探针，
  安装器按"无 Vulkan"降级回 CPU，不中断安装
- **marker 文件**：vulkan 二进制与 CPU vendor 版伴生 `.so` 完全相同，按文件
  不可区分——bundle 内 `.voice-cli-vulkan`（内容 `vulkan {VERSION}`）是档位
  唯一判据；档位切换时安装器自动互斥清理（cuda↔vulkan↔cpu）
- **行为变化**：`--skip-oss-cuda` 从"强制 CPU"变为"跳过 cuda 档仍可自动
  vulkan"；强制 CPU 用双 skip `--skip-oss-cuda --skip-oss-vulkan`
- **upgrade installed-first**：已装 CUDA/Vulkan bundle 的机器升级保留档位
  （修"驱动临时不可用时 CPU 二进制覆盖 CUDA 安装"旧问题）

**构建配方**（编译机 192.168.32.226，编译期无需 GPU）：

```bash
# 一次性依赖（glslc 来自 glslang-tools；libvulkan-dev 提供 find_package(Vulkan)）
# ⚠️ libclang-18-dev 必须装（bindgen 用）：缺它 bindgen generate() 静默失败并回退
# 预生成 bindings（无 vk 符号）→ whisper-rs 编译报 unresolved ggml_backend_vk_* ——
# 错误信息完全不提 libclang，0.2.34 构建时在此踩坑（2026-11-04 实测）
sudo apt install -y libvulkan-dev glslang-tools libclang-18-dev
# 构建（rpath $ORIGIN 必须——否则 systemd 下伴生 .so 找不到，启动 127）
RUSTFLAGS="-C link-arg=-Wl,-rpath,\$ORIGIN" \
  cargo build --release -p voice-cli --features vulkan
# 验证（必做）
readelf -d target/release/voice-cli | grep -E 'RUNPATH|RPATH'   # 应含 $ORIGIN
ldd target/release/voice-cli | grep vulkan                      # 应有 libvulkan.so.1 => 系统
# sherpa CPU .so 复用 CUDA 构建产物（libsherpa-onnx-c-api.so / libonnxruntime.so）
```

> **CUDA 产物 strip**：`strip target/release/voice-cli` 再打包（Vulkan 59M→52M；
> CUDA 的 .nv_fatbin 占大头 strip 不掉，见下）。

> **0.2.34 CUDA bundle 体积说明**（705M，0.2.33 是 158M）：两个原因，均属预期——
> 1. **架构覆盖修复**：0.2.33 的二进制实际只有 **sm_86 单架构**（`CMAKE_CUDA_ARCHITECTURES`
>    传成 UNINITIALIZED 未生效，native-only 编译；1080Ti/A6000/4090 上其实跑不了/靠运气）。
>    0.2.34 起是真 5 架构（61/75/80/86/89，`strings voice-cli | grep -c sm_86` 可验），
>    fatbin 745M 是多架构的合理代价
> 2. **sherpa 1.13.8 CUDA 包的 onnxruntime 1.28.2**：providers_cuda.so 593M
>    （1.13.3 时代是 104M，上游膨胀，非我们可控）

打包/上传/校验：

```bash
bash scripts/ci/pack-voice-cli-vulkan-linux-x64.sh 0.2.26
# 上传: oss://nuwa-packages/uploads/voice-cli/v0.2.26/voice-cli-vulkan-linux-x64-0.2.26.tar.gz
bash scripts/ci/verify-oss-voice-cli-vulkan-url.sh \
  https://nuwa-packages.oss-rg-china-mainland.aliyuncs.com/uploads/voice-cli/v0.2.26/voice-cli-vulkan-linux-x64-0.2.26.tar.gz
```

---

## 5. 路线图摘要

| 能力 | document-parser | voice-cli Mac | voice-cli Linux CUDA |
|------|-----------------|---------------|----------------------|
| `deploy-installer` 子命令 | ✅ | ✅ | ✅ |
| npm vendor 二进制 | ✅ darwin-arm64 | ✅ + dylib | ❌（走 OSS bundle） |
| 大依赖 OSS | venv | Whisper | CUDA / Vulkan bundle |
| 服务管理 | LaunchAgent / systemd | 同左 | systemd + cuda drop-in |

**未做（三期）**：TTS/Kokoro OSS、npm `vendor/linux-x64/`、同机 GPU 共存调优文档、Linux Whisper OSS manifest。

---

## 6. 发布前检查

- [ ] 发布分支已 push
- [ ] `manifest.json` 中 **`assetVersion`** 与 OSS 上实际文件名一致
- [ ] 若只发 CLI 小改、OSS 未变：**不要**误改 `assetVersion`
- [ ] **GPU bundle 与 npm 发版线对齐**：CUDA/Vulkan bundle 是独立手工构建（不走 CI 的
      版本注入）——发版含 voice-cli 代码变更时须确认 OSS 上的 bundle 也用同级代码
      重建过（bundle 内 `--version` 或装后 `/health` 的 version 应与发版线一致）；
      0.2.25 时代曾断代两周（bundle 停在旧代码，GPU 档用户缺修复且版本显示误导）
- [ ] venv + whisper-large-v3（及 Linux CUDA 若相关）已上传并 `verify-oss-*` 通过
- [ ] assetVersion 升版后，whisper / cuda / venv 等旧资产已在 OSS **服务端复制**
      （`copy_object`）到新版本命名（`{version}` 占位替换后 URL 不断链）
- [ ] GitHub `NPM_TOKEN` 已配置
- [ ] Mac Mini：`doctor` + `voice-cli install` +（可选）`document-parser install` 测通
- [ ] Mac Mini 验证使用 **≥ 当前 beta** 且安装账号已 **桌面登录**
- [ ] 正式 `deploy-vX.Y.Z` 仅在 beta 验证通过后打 tag
