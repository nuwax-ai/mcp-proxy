# voice-cli tensa GPU 后端（STT / TTS）

> 设计文档：`spec/TENSA_BACKEND_PLAN.md`（仓库本地）。本页是用户/运维视角的说明。

voice-cli 在 **Apple Metal / NVIDIA CUDA** 上可把 STT 与 TTS 的推理后端切换为
[tensa](https://github.com/tyrchen/tensa)（纯 Rust GPU 推理栈）。HTTP / WebSocket 接口**不变**，
只新增可选参数；CPU 平台继续使用 sherpa-onnx / whisper.cpp。

| 能力 | tensa 引擎 | 默认（GPU 构建） | 说明 |
|---|---|---|---|
| STT 批量 `/transcribe`、`/api/v1/tasks/transcribe*` | Cohere Transcribe 2 nano（456M FastConformer） | ✅ | 14 种语言（含中/英/日/韩）；词级时间戳；`clean` / `verbatim` 双模式；~40–100× RT |
| STT 流式 `WS /api/v1/stream/transcribe` | 同上 + 周期重解码 + Local Agreement 2 | ✅ | 离线模型模拟流式；`streaming.engine: whisper` 可切回真流式 |
| TTS `POST /api/v1/tts`、`/api/v1/tasks/tts`、`WS /api/v1/stream/tts` | VoxCPM2（48 kHz）/ IndexTTS-2.5（22.05k / 48k） | ✅ VoxCPM2 | 零样本克隆只需参考音频；`instruct` 风格 / `emotion` 情感控制 |

## 1. 构建

| 平台 | 命令 | 前置 |
|---|---|---|
| macOS（Apple Silicon，Metal） | `cargo build -p voice-cli --features tensa` | **完整 Xcode**（`xcrun metal`）。若 `xcode-select -p` 指向 CLT：`DEVELOPER_DIR=/Applications/Xcode.app/Contents/Developer` |
| Linux + NVIDIA（SM80+） | `cargo build -p voice-cli --features tensa-cuda` | 运行时需驱动自带 `libnvrtc.so`；**编译期无需 CUDA SDK** |
| CPU / x86_64 Docker / Windows | `cargo build -p voice-cli` | 不变；依赖树中不含 tensa |

Linux/Windows 上单独 `--features tensa` 没有 GPU 后端，`build.rs` 直接报错提示改用 `tensa-cuda`。

发布打包：macOS 用 `scripts/ci/pack-voice-cli-tensa.sh [VERSION]`（自动构建 + 打包 + `.meta.json`）；
Linux GPU 档（`voiceCliCuda`）按方案 A 用 `--features cuda,tensa-cuda` 构建走现有 cuda 打包流程（见
`crates/deploy-installer/doc/MAINTAINER.md`），不单独出包。CI 切片构建脚本支持 `VOICE_CLI_FEATURES` 透传
（darwin-arm64 默认 `tensa`）。

依赖与工具链注意：
- tensa workspace 要求 **Rust ≥ 1.100**（本仓库默认构建仍是 1.94 即可；开 feature 的构建请用新稳定版工具链）。
- 四个 tensa 依赖以 `git + tag v0.1.0-nuwax.2`（基于上游 `fe2fc4f`）（fork `soddygo/tensa`）引入。**即使不开 feature，Cargo 仍会解析并拉取该
  git 依赖**（写入 `Cargo.lock`），CPU 构建首次需要能访问 GitHub 或已 vendor；离线/vendor 环境需把该 git 源一并预置。
- `--features tensa-cuda` 只启用 tensa CUDA；想同时让 whisper 走 CUDA 需再加 `cuda`（即 `--features cuda,tensa-cuda`，GPU 档 bundle 用此组合）。

## 2. 模型

```bash
voice-cli model download tensa-cohere     # STT：CohereLabs/cohere-transcribe-2.0-nano   ~0.9 GB
voice-cli model download tensa-voxcpm     # TTS：mlx-community/VoxCPM2-8bit              ~3.2 GB
voice-cli model download tensa-indextts   # TTS：yunfengwang/IndexTTS-2.5-mlx            ~4.6 GB
voice-cli model list                      # 显示三档状态（✓ / ◌ 不完整 / ○ 未下载）
```

- 目录：STT → `{whisper.models_dir}/tensa/<name>`；TTS → `{tts.engine.models_dir}/tensa/<name>`，与 config
  默认 `model_dir` 一致，下载后无需改配置。
- 国内网络：`HF_ENDPOINT=https://hf-mirror.com`。注意 hf-mirror 对**小文件**会 308 到 huggingface.co，
  需配 `HTTPS_PROXY`；下载器按完整文件树拉取并校验必备清单，缺文件会明确报错（而不是像
  `tensa pull` 那样静默漏拉）。支持 HTTP Range 断点续传（`.part`）。

## 3. 配置

GPU 构建下**三个后端默认即 tensa**（STT 批量 / STT 流式 / TTS=voxcpm），零配置可用：

```yaml
whisper:
  engine:
    backend: tensa            # 默认（GPU 构建）；CPU 构建默认 whisper
    tensa:
      model_dir: models/tensa/cohere-transcribe-2.0-nano   # 缺省即此
      precision: bf16         # bf16 | q8 | q4
      pool_size: 1
      preload: false          # true = 启动即加载
      mode: clean             # clean（去口水词，默认）| verbatim
  streaming:
    engine: tensa             # 默认（GPU 构建）；whisper = 切回真流式
tts:
  enabled: true
  engine:
    backend: voxcpm           # 默认（GPU 构建）；indextts / kokoro / zipvoice
    tensa:
      voxcpm:   { model_dir: models/tts/tensa/VoxCPM2-8bit, inference_timesteps: 10, cfg_value: 2.0 }
      indextts: { model_dir: models/tts/tensa/IndexTTS-2.5-mlx, sample_rate: 22050 }
      pool_size: 1
```

**升级保护**：选中了 tensa（无论是平台默认还是**显式**配置——`server init` 生成的模板在 GPU 构建下会显式写入
`backend: tensa`）但 tensa 模型未就绪时，加载期一律自动回退到 whisper / kokoro 并在启动日志输出醒目提示
（可操作下载命令）；服务不中断。模型就绪时按配置生效。

## 4. HTTP 变更（全部为可选新增）

| 接口 | 新增 |
|---|---|
| `POST /transcribe` | 表单 `engine=tensa`；`mode=clean\|verbatim`（仅 tensa） |
| `TranscriptionResponse` | `words: [{start,end,text}]`、`mode`（仅 tensa 填充） |
| `POST /api/v1/tts`、`POST /api/v1/tasks/tts` | `instruct`（VoxCPM）、`emotion`（IndexTTS 8 类：happy/angry/sad/afraid/disgusted/melancholic/surprised/calm）、`cfg_value`、`inference_timesteps`；`model` 新值 `voxcpm` / `indextts` |
| `GET /api/v1/tts/voices` | tensa 下返回 `voices: [{id, name, kind}]` |
| `WS /api/v1/stream/tts` | start 帧新增同名可选字段；`model` 可选后端 |
| `WS /api/v1/stream/transcribe` | 协议不变；引擎由 `streaming.engine` 决定（tensa 忽略 `model` / `initial_prompt`） |

参数兼容：`sid` / `length_scale` 在 tensa 下忽略（warn）；`reference_audio`（base64 WAV）直接作为克隆源，
`reference_text` 从"zipvoice 必填"放宽为可选（有值 → VoxCPM continuation 模式）。

## 5. 实测性能（release）

| 项目 | Apple M5 Max（Metal 4） | RTX 3090（CUDA，SM86） |
|---|---|---|
| STT Cohere nano，25 s 音频（纯推理） | 0.19 s（≈134× 实时） | 0.53 s（≈47× 实时） |
| TTS VoxCPM2-4bit，~3 s 音频（warm） | 2.0–2.2 s（RTF ≈ 0.6） | 0.76–0.99 s（RTF ≈ 0.25） |
| 显存（STT+TTS 常驻） | 统一内存 | 约 4.4 GiB |

首次请求含模型加载（Cohere 冷启动 ~8 s / VoxCPM ~8 s，视磁盘而定）；`preload: true` 可提前加载。

## 5.1 完整 GPU 档实测（`--features cuda,tensa-cuda`，RTX 3090）

2026-12-15 在 RTX 3090（driver 595 + CUDA 12.6 toolkit）实测：release 构建 8m19s（binary 816MB），按
bundle 布局（binary + 4 个 sherpa CUDA .so，rpath `$ORIGIN`）直接启动；日志 `tensa GPU backend ready
device="NVIDIA GeForce RTX 3090"`，tensa 集成脚本 16/16 通过；同二进制里 whisper large-v3（`engine=whisper`）
走 CUDA0 成功；Kokoro `tts.engine.provider: cuda` 需另补 **CUDA 12.9 runtime（libcudart）+ cuDNN 9**
（只有 12.6 toolkit 时 provider 加载 abort），补齐后 24 kHz 输出正常。详见 MAINTAINER 构建配方注释。

## 6. 效果验证（官方测试集）

**STT**（Cohere 官方 28 条 FLEURS，14 语言×2，CUDA 实测）：
- 与官方 `outputs` **27/28 逐字一致**（仅 1 条日语 5 处编辑差异）；clean 模式对人工 reference 的
  micro 编辑错误率 **6.99%**；RTF **0.023（≈43× 实时）**
- `mode=verbatim` 输出与官方 verbatim 一致；词级时间戳 28/28 有值
- ⚠️ 自动语种识别只在 zh/ja 下回填 `language`（按脚本启发式）；其它语言建议显式传 `language`

**TTS**（Cohere STT 往返可懂度）：VoxCPM2 4bit/8bit 中英文、instruct、speed、克隆、continuation
**往返 0 错**；IndexTTS 克隆 + 4 种情感均 0 错，情感对时长/响度影响明显。48 kHz hi-fi 需额外
`AEmotionStudio/lavasr-models` enhancer（57 MB）：`model download tensa-indextts` 会自动一并拉到引擎
读取的 HF hub cache 固定 revision 路径（`HF_HUB_CACHE` → `HF_HOME/hub` → `~/.cache/huggingface/hub`）；
`model list` 会显示 `48k enhancer ✓/○`。已下过主模型但缺 enhancer 时，重跑 `model download tensa-indextts`
会补拉；`model remove tensa-indextts` 会一并清理 HF cache 里的 enhancer（所有候选 root 都查）。

## 7. 已知差异

- STT 语言：Cohere 14 种（ar de el en es fr it ja ko nl pl pt vi zh），非 whisper 的 ~100 种；不支持的语种返回 400。
- `segments[].text` 由词级 token 聚合，不含标点（`text` 字段含）；`words[]` 原样透出。
- 显存：Cohere ~1.5 GiB、VoxCPM ~3.5 GiB、IndexTTS ~3.6 GiB 常驻（懒加载后不释放）；`pool_size` 慎调。
- Windows：无 tensa 后端（Metal/CUDA only）；Windows 构建默认 whisper/kokoro，配置 `backend: tensa` 启动即报错。
- 流式 STT 是"周期重解码 + LA2"，首字延迟特性与 whisper 不同；`decode_interval_sec` 可调。
