---
id: data-transform
name: CSV JSON SQLite 数据处理
description: 用 Python 标准库在项目内转换结构化数据并核对行数金额和文件摘要
triggers: [CSV 数据, JSON 转换, SQLite 汇总, data transform]
requiredTools: [read, terminal, filesystem]
dependencies: [runtime.python]
source: builtin
---

## 依赖
- 需要当前授权的文件读取、终端、文件交付和可用 Python 3；只使用标准库 `csv/json/sqlite3/decimal/hashlib`，无需 pip。先查 `skill_read` 和项目能力；实际导入失败则受阻，不自动安装或借用宿主环境。
- 输入只限用户批准的项目文件；不上传原始数据，不把个人资料、密钥或本次执行记录保存为技能。

## 步骤
1. 确认输入编码、分隔符、字段、空值/重复值规则、金额精度和输出位置；先用小样本核对。不要对未知 SQLite 输入执行 SQL 脚本或扩展，读取现有数据库使用 `mode=ro`、固定查询与参数绑定。
2. 以下小夹具以 `input/amounts.csv` 为输入，必须恰有 `category,amount` 两列；金额为不超过两位小数的非负数，单位转为整数分。真实任务先明确业务规则再改示例，不默默丢弃非法行。
3. 通过已授权 `terminal` 执行下面的 Python。使用新文件名、不覆盖输入或既有产物；大文件改为流式分批并设资源上限。

```python
import csv, hashlib, json, sqlite3
from decimal import Decimal, InvalidOperation
from pathlib import Path

root = Path.cwd().resolve()
source = root / "input/amounts.csv"
if not source.resolve().is_relative_to(root) or source.stat().st_size > 1_000_000:
    raise SystemExit("BLOCKED: 输入越界或过大")
rows = []
with source.open(encoding="utf-8", newline="") as handle:
    reader = csv.DictReader(handle)
    if reader.fieldnames != ["category", "amount"]:
        raise SystemExit("BLOCKED: CSV 字段不符合约定")
    for row in reader:
        try:
            value = Decimal(row["amount"]) * 100
            if not value.is_finite() or value < 0 or value > 10**12 or value != value.to_integral_value():
                raise ValueError("金额精度或范围不合法")
            if None in row or not row["category"] or len(row["category"]) > 100:
                raise ValueError("分类不合法")
            rows.append((row["category"], int(value)))
        except (InvalidOperation, ValueError, TypeError):
            raise SystemExit("BLOCKED: CSV 存在非法行，不生成结果")
if not rows or len(rows) > 10000:
    raise SystemExit("BLOCKED: 输入行数不合法")
totals = {}
for category, cents in rows:
    totals[category] = totals.get(category, 0) + cents
summary = [{"category": key, "cents": totals[key]} for key in sorted(totals)]
out = root / "artifacts"
if out.is_symlink():
    raise SystemExit("BLOCKED: 产物目录不能是符号链接")
paths = [out / name for name in ("data.json", "data.csv", "data.sqlite")]
manifest = out / "data.manifest.json"
if any(path.exists() or path.is_symlink() for path in [*paths, manifest]):
    raise SystemExit("BLOCKED: 产物已存在，不覆盖")
out.mkdir(exist_ok=True)
with paths[0].open("x", encoding="utf-8") as handle:
    json.dump({"rows": len(rows), "totalCents": sum(totals.values()), "groups": summary}, handle, ensure_ascii=False)
with paths[1].open("x", encoding="utf-8", newline="") as handle:
    writer = csv.writer(handle)
    writer.writerow(["category", "cents"])
    writer.writerows((row["category"], row["cents"]) for row in summary)
# 预留新文件再连接，拒绝覆盖旧数据库；不执行来自输入的 SQL。
with paths[2].open("xb"):
    pass
with sqlite3.connect(paths[2]) as connection:
    connection.execute("CREATE TABLE amounts(category TEXT NOT NULL, cents INTEGER NOT NULL)")
    connection.executemany("INSERT INTO amounts VALUES (?, ?)", rows)
with sqlite3.connect(paths[2].as_uri() + "?mode=ro", uri=True) as connection:
    assert connection.execute("PRAGMA integrity_check").fetchone() == ("ok",)
    assert connection.execute("SELECT COUNT(*), SUM(cents) FROM amounts").fetchone() == (len(rows), sum(totals.values()))
loaded = json.loads(paths[0].read_text(encoding="utf-8"))
assert loaded["groups"] == summary and loaded["rows"] == len(rows)
with paths[1].open(encoding="utf-8", newline="") as handle:
    assert list(csv.reader(handle))[1:] == [[row["category"], str(row["cents"])] for row in summary]
checks = [{"path": str(path.relative_to(root)), "bytes": path.stat().st_size,
           "sha256": hashlib.sha256(path.read_bytes()).hexdigest()} for path in paths]
with manifest.open("x", encoding="utf-8") as handle:
    json.dump(checks, handle)
print(json.dumps(checks))
```

4. 回读三种产物，比较行数、分类总额和金额精度，保留原输入不变；按实际结果通过 `filesystem op=send_file path=artifacts/data.json` 等交付，不编造下载链接。摘要同时保存于 `artifacts/data.manifest.json`，可与真实文件独立重算比较；工具文本中的长摘要可能因脱敏显示 `***`，不能把掩码当作校验值。

## 退出条件
- CSV/JSON 能重新解析；SQLite 只读重开、完整性检查和行数/金额核对通过；交付路径、大小和 SHA-256 来自真实文件。

## 失败处理
- 缺解释器/模块、输入不合法、解析异常、磁盘/权限/预算不足时明确受阻；半成品不交付为成功，不自动安装依赖或越界写入。
- 向电子表格导出任意字符串时另行处理公式注入风险；示例不授权执行 CSV 单元格或输入 SQL。

## 可重复验收
- 合成输入三行 `A,1.25`、`B,2.00`、`A,0.75`，预期 3 行、总计 400 分，A/B 各 200 分；三种输出重开核对且原文件摘要不变。
- 非数字、三位小数、空分类、额外列必须失败；同目录重复运行不得覆盖产物。
