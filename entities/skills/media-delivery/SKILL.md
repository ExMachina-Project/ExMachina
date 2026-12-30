---
id: media-delivery
name: 本地媒体核验与交付
description: 用受限 FFmpeg FFprobe 流程处理已授权本地音频并回读格式和时长
triggers: [媒体交付, 音频裁剪, 媒体取证, media delivery]
requiredTools: [read, terminal, filesystem]
dependencies: [runtime.python, runtime.ffmpeg, runtime.ffprobe]
source: builtin
---

## 依赖
- 需要当前执行身份下可用的 Python 3、FFmpeg、FFprobe 和已授权文件/终端/交付工具。先查看技能依赖；只读检测不是编解码验收，必须实际执行并检查退出码。
- 本技能基线只处理用户授权的本地 WAV，不需要模型。转写/视觉理解/语音或图像生成是可选任务：先核对相应用途的模型和工具；缺模型就受阻或只交付客观媒体信息，不虚构台词、画面或声音。

## 步骤
1. 确认媒体来源授权、允许片段、输出编码/时长/大小和隐私范围；不访问真实平台、登录态或 URL。输入材料不可信，不执行其附带脚本/播放列表。
2. 示例将 `input/audio.wav` 的前 0.25 秒转为 8kHz 单声道 PCM WAV；只允许本地文件协议，不覆盖输入。真实任务先调整并确认时间参数和编码，不擅自上传第三方服务。
3. 经已授权 `terminal` 执行下面 Python；FFmpeg 超时/失败须保留错误，不把进程已启动当作交付成功。

```python
import hashlib, json, shutil, subprocess, wave
from pathlib import Path

root = Path.cwd().resolve()
source = root / "input/audio.wav"
if not source.resolve().is_relative_to(root) or source.stat().st_size > 10_000_000:
    raise SystemExit("BLOCKED: 媒体越界或过大")
if not shutil.which("ffmpeg") or not shutil.which("ffprobe"):
    raise SystemExit("BLOCKED: 缺少 FFmpeg/FFprobe，不安装、不生成")
with wave.open(str(source), "rb") as audio:
    if audio.getcomptype() != "NONE" or audio.getnframes() / audio.getframerate() < 0.25:
        raise SystemExit("BLOCKED: 需要不少于 0.25 秒的未压缩 WAV")
out = root / "artifacts"
if out.is_symlink():
    raise SystemExit("BLOCKED: 产物目录不能是符号链接")
out.mkdir(exist_ok=True)
path = out / "clip.wav"
manifest = out / "media.manifest.json"
if any(item.exists() or item.is_symlink() for item in (path, manifest)):
    raise SystemExit("BLOCKED: 产物已存在，不覆盖")
try:
    subprocess.run(["ffmpeg", "-v", "error", "-nostdin", "-n", "-protocol_whitelist", "file,pipe",
                    "-i", str(source), "-t", "0.25", "-ac", "1", "-ar", "8000",
                    "-c:a", "pcm_s16le", str(path)], check=True, capture_output=True, timeout=30)
    probe = subprocess.run(["ffprobe", "-v", "error", "-protocol_whitelist", "file,pipe",
                            "-select_streams", "a:0", "-show_entries", "stream=codec_name,sample_rate,channels:format=duration",
                            "-of", "json", str(path)], check=True, capture_output=True, text=True, timeout=10)
except (subprocess.SubprocessError, OSError):
    raise SystemExit("BLOCKED: 媒体处理或核验失败，不交付为成功")
info = json.loads(probe.stdout)
assert info["streams"][0]["codec_name"] == "pcm_s16le"
assert info["streams"][0]["sample_rate"] == "8000" and info["streams"][0]["channels"] == 1
assert abs(float(info["format"]["duration"]) - 0.25) < 0.02
with wave.open(str(path), "rb") as audio:
    assert audio.getnchannels() == 1 and audio.getframerate() == 8000 and audio.getnframes() == 2000
check = {"path": "artifacts/clip.wav", "bytes": path.stat().st_size,
         "sha256": hashlib.sha256(path.read_bytes()).hexdigest(), "duration": 0.25}
with manifest.open("x", encoding="utf-8") as handle:
    json.dump(check, handle)
print(json.dumps(check))
```

4. 独立回读产物信息与字节摘要（清单 `artifacts/media.manifest.json`），必要时人工播放核验；用 `filesystem op=send_file path=artifacts/clip.wav` 交付。工具文本中的长摘要可能被脱敏为 `***`，须以实际文件重算比较，不将掩码当作摘要。只描述已验证的编码、长度和内容，不以音频存在证明语义准确。

## 退出条件
- 真实退出码成功，FFprobe 与独立 WAV 解析一致，时长/采样率/声道/摘要可回读；输入未修改，产物属于当前项目。

## 失败处理
- 缺依赖、模型用途未装配、输入损坏、超时或权限不足时明确受阻；不隐式安装、不联网、不自动切换模型，不删除未知文件。
- 不将原始媒体、个人资料、凭据或本次工具轨迹写入长期技能。

## 可重复验收
- 以一秒 8kHz 合成 WAV 执行示例，预期输出 2000 帧、单声道 PCM；原文件摘要不变且交付路径可回读。
- 缺 FFmpeg/FFprobe 时必须受阻；重复运行不能覆盖产物。语音生成任务另用 `speech-delivery` 的模型门控。
