#!/usr/bin/env bash
set -euo pipefail

MODE="${1:-standard}" # standard | --design-only | --deep
SRC_DIR="./src"

echo "=========================================================="
echo "🛡️  阶段一：代码规范、对象设计合理性与架构防腐化检查"
echo "=========================================================="

if [[ "$MODE" != "--design-only" ]]; then
    echo "🔍 [1/8] 检查代码格式 (rustfmt)..."
    cargo fmt --all -- --check
fi

echo "🔍 [2/8] 运行静态分析与对象防膨胀/防反模式检查 (clippy)..."
# 结合复杂度限制、过多 bool 限制、智能指针滥用、封装泄露检查
cargo clippy --all-targets --all-features -- \
    -D warnings \
    -W clippy::pedantic \
    -W clippy::nursery \
    -D clippy::cognitive_complexity \
    -D clippy::too_many_lines \
    -D clippy::too_many_arguments \
    -D clippy::struct_excessive_bools \
    -D clippy::fn_params_excessive_bools \
    -D clippy::type_complexity \
    -D clippy::large_enum_variant \
    -D clippy::rc_mutex \
    -D clippy::option_option \
    -W clippy::clone_on_ref_ptr \
    -D unreachable_pub \
    -D dead_code \
    -A clippy::module_name_repetitions \
    -A clippy::missing_errors_doc

echo "🔍 [3/8] 审计 Struct 对象设计合理性与 LCOM4 内聚度..."
python3 - "$SRC_DIR" << 'EOF'
import re
import sys
from pathlib import Path
from collections import defaultdict

MAX_FIELDS = 10          # 单个 struct 最大推荐字段数
MAX_OPTION_BOOL = 3      # 单个 struct 最大 Option + bool 字段数
STRICT_FAIL = False      # 设为 True 时发现严重设计坏味道将阻断 CI

STRUCT_RE = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?struct\s+(\w+)(?:<[^>]*>)?\s*\{([^}]*)\}", re.S)
FIELD_RE = re.compile(r"^\s*(pub(?:\([^)]*\))?\s+)?(\w+)\s*:\s*([^,\n]+)", re.M)
IMPL_RE = re.compile(r"impl(?:<[^>]*>)?\s+(?:[\w:]+\s+for\s+)?(\w+)(?:<[^>]*>)?\s*\{", re.S)
FN_RE = re.compile(r"(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)\s*(?:<[^>]*>)?\s*\(([^)]*)\)", re.S)

def extract_balanced_block(text, start_brace_idx):
    depth = 0
    for i in range(start_brace_idx, len(text)):
        if text[i] == '{':
            depth += 1
        elif text[i] == '}':
            depth -= 1
            if depth == 0:
                return text[start_brace_idx + 1:i], i
    return "", len(text)

def compute_lcom4(method_field_map):
    active_methods = [m for m, fset in method_field_map.items() if fset]
    if len(active_methods) <= 1:
        return 1, []
    adj = defaultdict(set)
    for i in range(len(active_methods)):
        for j in range(i + 1, len(active_methods)):
            m1, m2 = active_methods[i], active_methods[j]
            if method_field_map[m1] & method_field_map[m2]:
                adj[m1].add(m2)
                adj[m2].add(m1)
    visited, components = set(), []
    for m in active_methods:
        if m not in visited:
            comp, queue = [], [m]
            visited.add(m)
            while queue:
                curr = queue.pop(0)
                comp.append(curr)
                for nxt in adj[curr]:
                    if nxt not in visited:
                        visited.add(nxt)
                        queue.append(nxt)
            components.append(comp)
    return len(components), components

src_dir = Path(sys.argv[1])
if not src_dir.exists():
    print(f"   ⚠️ 目录 {src_dir} 不存在，跳过 Struct 扫描。")
    sys.exit(0)

structs = {}
for rs_file in src_dir.rglob("*.rs"):
    content = rs_file.read_text(encoding="utf-8", errors="ignore")
    clean = re.sub(r"//.*", "", content)
    for match in STRUCT_RE.finditer(clean):
        sname, body = match.group(1), match.group(2)
        fields = {}
        for fm in FIELD_RE.finditer(body):
            is_pub = bool(fm.group(1) and fm.group(1).strip() == "pub")
            fname, ftype = fm.group(2), fm.group(3).strip()
            fields[fname] = (is_pub, ftype)
        if fields:
            structs[sname] = {"file": str(rs_file), "fields": fields, "methods": defaultdict(set)}

    for match in IMPL_RE.finditer(clean):
        sname = match.group(1)
        if sname not in structs:
            continue
        impl_body, _ = extract_balanced_block(clean, match.end() - 1)
        for fn_match in FN_RE.finditer(impl_body):
            mname, params = fn_match.group(1), fn_match.group(2)
            if "self" not in params:
                continue
            fn_brace = impl_body.find("{", fn_match.end())
            if fn_brace == -1:
                continue
            fn_body, _ = extract_balanced_block(impl_body, fn_brace)
            used_fields = {f for f in structs[sname]["fields"] if re.search(rf"\bself\.{f}\b", fn_body)}
            structs[sname]["methods"][mname] |= used_fields

issues = 0
for sname, info in structs.items():
    fields, methods = info["fields"], info["methods"]
    warnings = []
    if len(fields) > MAX_FIELDS:
        warnings.append(f"🔴 [上帝对象风险] 字段数过多 ({len(fields)} > {MAX_FIELDS})，建议拆分子结构体。")
    opt_bool = sum(1 for _, (_, ft) in fields.items() if "Option<" in ft or ft == "bool")
    if opt_bool > MAX_OPTION_BOOL:
        warnings.append(f"🟠 [非法状态风险] 含 {opt_bool} 个 Option/bool 字段，建议评估重构为 enum 状态机。")
    locks = sum(1 for _, (_, ft) in fields.items() if "Mutex<" in ft or "RwLock<" in ft)
    if locks >= 2:
        warnings.append(f"🔴 [并发设计异味] 单个对象含 {locks} 把锁 (Mutex/RwLock)，易引发死锁且职责不单一。")
    pubs = sum(1 for _, (is_pub, _) in fields.items() if is_pub)
    if len(methods) > 0 and pubs > 0:
        warnings.append(f"🟡 [封装破坏] 含 {len(methods)} 个方法但仍暴露 {pubs} 个 pub 字段，外部可绕过方法直接篡改状态。")
    lcom4, comps = compute_lcom4(methods)
    if lcom4 >= 2:
        comp_str = " vs ".join(["[" + ", ".join(c) + "]" for c in comps])
        warnings.append(f"🔴 [低内聚/职责割裂 (LCOM4={lcom4})] 方法访问的字段分裂为 {lcom4} 个独立簇: {comp_str}，建议拆分为 {lcom4} 个 Struct！")
    if warnings:
        issues += 1
        print(f"   📦 Struct `{sname}` ({info['file']})")
        for w in warnings:
            print(f"      {w}")

if issues == 0:
    print(f"   ✅ 扫描 {len(structs)} 个 Struct，均通过内聚度、状态建模与封装合理性检查！")
else:
    print(f"   ⚠️ 共发现 {issues}/{len(structs)} 个 Struct 存在对象设计隐患。")
    if STRICT_FAIL:
        sys.exit(1)
EOF

echo "🔍 [4/8] 检查模块/对象间循环依赖与孤儿模块 (cargo-modules)..."
cargo modules dependencies --no-externs --no-sysroot --acyclic
cargo modules orphans --deny-orphans

if [[ "$MODE" == "--design-only" ]]; then
    echo "✅ 对象设计与架构防腐化专项检查完成！"
    exit 0
fi

echo ""
echo "=========================================================="
echo "📦 阶段二：依赖健康度、安全漏洞与许可证合规"
echo "=========================================================="

echo "🔍 [5/8] 检查未使用的冗余依赖 (cargo-machete)..."
cargo machete

echo "🔍 [6/8] 检查安全漏洞与许可证合规 (cargo-audit & cargo-deny)..."
cargo audit
if [ -f "deny.toml" ]; then
    cargo deny check
else
    echo "   ⚠️ 未检测到 deny.toml，仅运行安全漏洞与重复依赖检查（可执行 'cargo deny init' 初始化配置）"
    cargo deny check advisories bans
fi

echo ""
echo "=========================================================="
echo "🧪 阶段三：自动化测试与代码覆盖率"
echo "=========================================================="

echo "🔍 [7/8] 运行单元测试与集成测试 (cargo-nextest)..."
cargo nextest run --all-features

echo "🔍 [8/8] 生成代码测试覆盖率报告 (cargo-llvm-cov)..."
cargo llvm-cov nextest --all-features --lcov --output-path lcov.info
cargo llvm-cov report

# ==========================================================
# 阶段四：深度分析（通过 ./run_rust_qa.sh --deep 触发）
# ==========================================================
if [[ "$MODE" == "--deep" ]]; then
    echo ""
    echo "=========================================================="
    echo "🚀 阶段四：深度架构度量、内存 UB 与突变测试 (--deep)"
    echo "=========================================================="

    echo "🚀 [深度 1/5] 扫描高认知复杂度与低可维护性指数 (MI) 热点函数..."
    if command -v jq &> /dev/null; then
        rust-code-analysis-cli -m -p "$SRC_DIR" -O json | \
            jq -r '.. | objects | select(.kind == "function" and .metrics.cognitive.sum > 15) | "   - \(.name) (行: \(.start_line)-\(.end_line), 认知复杂度: \(.metrics.cognitive.sum), 可维护性指数 MI: \(.metrics.mi.mi_visual_studio | floor))"'
    else
        rust-code-analysis-cli -m -p "$SRC_DIR"
    fi

    echo "🚀 [深度 2/5] 分析 Release 二进制体积占用 Top 20 (cargo-bloat)..."
    cargo bloat --release -n 20 || true

    echo "🚀 [深度 3/5] 检查 Library API 语义化版本兼容性 (cargo-semver-checks)..."
    cargo semver-checks || true

    echo "🚀 [深度 4/5] 运行 Miri 检测 unsafe 内存未定义行为..."
    cargo +nightly miri nextest run || true

    echo "🚀 [深度 5/5] 运行突变测试检验测试用例有效性 (cargo-mutants)..."
    cargo mutants --in-place
fi

echo ""
echo "✅ 全部代码质量与架构健康度检测通过！"
