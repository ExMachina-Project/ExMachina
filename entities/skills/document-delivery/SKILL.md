---
id: document-delivery
name: 文档生成提取与交付
description: 按明确格式验证解析依赖再生成并重开 Markdown PDF DOCX XLSX 小文档
triggers: [文档交付, PDF 提取, DOCX 生成, XLSX 生成, document delivery]
requiredTools: [read, terminal, filesystem]
dependencies: [runtime.python, document.adapters]
source: builtin
---

## 依赖
- Python 3；Markdown 使用标准库，PDF 需要 `reportlab` 和 `pypdf`，DOCX 需要 `python-docx`（模块 `docx`），XLSX 需要 `openpyxl`。不宣称支持任意二进制文档、OCR、宏、密码破解或完整排版保真。
- `skill_read` 中 `document.adapters` 为 `declared_unverified`：只读目录不会导入第三方模块。必须按本次选定格式显式导入并实际重开；缺解析器/生成器就 `BLOCKED`，不能只因文件扩展名存在而宣称就绪。可选择已安装依赖的可选数据工作台；不得自动 pip 安装。

## 步骤
1. 确认批准的输入/输出、格式、必要字段、页数/大小限制、隐私与字体；只读取项目内文件。未知/不可信文档按外部数据处理，不执行宏、公式、外部链接或附带脚本。
2. 准备 `input/document.json`，字段 `format` 为 `markdown/pdf/docx/xlsx`，`text` 为要生成并回读的单段文字。下例用 ASCII 合成标记；真实 PDF 中文须额外配置获准的可嵌入字体并验证提取/显示，不能假定默认字体支持中文。
3. 经已授权 `terminal` 执行示例。它先验证所选依赖，缺失时不生成文件；不覆盖既有结果。实际提取已有 PDF/DOCX/XLSX 时同样限定大小，显式使用所选解析器只读打开，并核对来源页/段/表格坐标。

```python
import hashlib, importlib, json
from pathlib import Path

root = Path.cwd().resolve()
source = root / "input/document.json"
if not source.resolve().is_relative_to(root) or source.stat().st_size > 32768:
    raise SystemExit("BLOCKED: 文档输入越界或过大")
item = json.loads(source.read_text(encoding="utf-8"))
kind, text = item["format"], item["text"]
modules = {"markdown": [], "pdf": ["reportlab.pdfgen.canvas", "pypdf"],
           "docx": ["docx"], "xlsx": ["openpyxl"]}
if kind not in modules or not isinstance(text, str) or not text.strip() or len(text) > 2000:
    raise SystemExit("BLOCKED: 不支持的格式或文字")
try:
    loaded = [importlib.import_module(name) for name in modules[kind]]
except ImportError:
    raise SystemExit("BLOCKED: 所选文档格式缺少解析器或生成器，不安装、不生成")
out = root / "artifacts"
if out.is_symlink():
    raise SystemExit("BLOCKED: 产物目录不能是符号链接")
out.mkdir(exist_ok=True)
path = out / ("document." + {"markdown": "md"}.get(kind, kind))
manifest = out / "document.manifest.json"
if manifest.exists() or manifest.is_symlink():
    raise SystemExit("BLOCKED: 产物校验清单已存在，不覆盖")
with path.open("xb") as handle:
    if kind == "markdown":
        handle.write(("# 文档\n\n" + text + "\n").encode("utf-8"))
    elif kind == "pdf":
        canvas = loaded[0].Canvas(handle, pagesize=(600, 200))
        canvas.drawString(24, 150, text)
        canvas.save()
    elif kind == "docx":
        document = loaded[0].Document()
        document.add_paragraph(text)
        document.save(handle)
    else:
        workbook = loaded[0].Workbook()
        workbook.active["A1"] = text
        workbook.active["A1"].data_type = "s"  # 不把输入当作公式
        workbook.save(handle)
if kind == "markdown":
    extracted = path.read_text(encoding="utf-8")
elif kind == "pdf":
    extracted = "\n".join(page.extract_text() or "" for page in loaded[1].PdfReader(path).pages)
elif kind == "docx":
    extracted = "\n".join(paragraph.text for paragraph in loaded[0].Document(path).paragraphs)
else:
    workbook = loaded[0].load_workbook(path, read_only=True, data_only=False, keep_links=False)
    try:
        cell = workbook.active["A1"]
        assert cell.data_type != "f"
        extracted = cell.value
    finally:
        workbook.close()
if text not in extracted:
    raise SystemExit("BLOCKED: 文档重开后关键内容不符，不交付为成功")
check = {"path": str(path.relative_to(root)), "bytes": path.stat().st_size,
         "sha256": hashlib.sha256(path.read_bytes()).hexdigest(), "reread": True}
with manifest.open("x", encoding="utf-8") as handle:
    json.dump(check, handle)
print(json.dumps(check))
```

4. 除格式可解析外核对必要内容、字体/页数/单元格和空白结果；二进制不能用普通 `read` 文本代替解析器。通过后才用 `filesystem op=send_file` 和实际相对路径交付，不构造伪造 URL。校验清单在 `artifacts/document.manifest.json`；长 SHA-256 在工具文本中可能被脱敏，须用实际文件重算对比，掩码不是校验值。

## 退出条件
- 所选格式真正生成、由解析器重开且关键内容一致；输入未改动，路径、字节数、摘要和依赖缺口可核对。

## 失败处理
- 缺依赖、损坏/加密输入、字体无法核验、超资源上限、模型槽位或权限缺失时受阻；只有用户接受才能改交 Markdown/纯文本，不以改扩展名冒充格式转换。
- 半成品不登记成功；不覆盖原件，不保存个人资料、密钥或执行流水为技能。

## 可重复验收
- 分别用四种 `format` 和合成标记执行示例，独立解析产物；以不加载第三方包的 Python 环境复现 PDF/DOCX/XLSX 缺解析器分支，必须 `BLOCKED` 且无产物。
- 此为技能示例验收，不等于可选容器镜像已验收；容器格式适配另以实际镜像验证。
