#!/usr/bin/env bash
# ==============================================================================
# Google Go 代码质量与对象设计合理性全量检测脚本
# 用法:
#   ./check-go-quality.sh                  # 检测当前目录 (./...)
#   ./check-go-quality.sh ./internal/...   # 检测指定包路径
#   ./check-go-quality.sh --install-tools  # 自动安装所需官方静态分析工具
# ==============================================================================

set -euo pipefail

# 颜色定义
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

# 对象设计阈值配置（可通过环境变量覆盖）
MAX_STRUCT_FIELDS="${MAX_STRUCT_FIELDS:-12}"       # 单个 Struct 最大字段数 (超过视为疑似上帝对象)
MAX_STRUCT_METHODS="${MAX_STRUCT_METHODS:-15}"     # 单个 Struct 最大导出方法数
MAX_INTERFACE_METHODS="${MAX_INTERFACE_METHODS:-5}" # 单个 Interface 最大方法数 (Google/Go 提倡小接口)
MAX_FUNC_PARAMS="${MAX_FUNC_PARAMS:-5}"            # 单个方法最大参数个数 (超过建议封装为参数对象)

TARGET_PKG="${1:-./...}"
EXIT_CODE=0

log_step() { echo -e "\n${BLUE}===> $1${NC}"; }
log_ok()   { echo -e "${GREEN}[PASS] $1${NC}"; }
log_warn() { echo -e "${YELLOW}[WARN] $1${NC}"; }
log_err()  { echo -e "${RED}[FAIL] $1${NC}"; EXIT_CODE=1; }

# ------------------------------------------------------------------------------
# 0. 可选：一键安装官方分析工具
# ------------------------------------------------------------------------------
if [[ "${1:-}" == "--install-tools" ]]; then
    log_step "正在安装 Go 官方与社区质量检测工具..."
    go install github.com/golangci/golangci-lint/cmd/golangci-lint@latest
    go install golang.org/x/tools/cmd/deadcode@latest
    go install golang.org/x/vuln/cmd/govulncheck@latest
    go install github.com/arch-go/arch-go@latest
    log_ok "所有工具安装完成！"
    exit 0
fi

# 检查基础 Go 环境
if ! command -v go >/dev/null 2>&1; then
    log_err "未检测到 go 命令，请先安装 Go 环境。"
    exit 1
fi

# ------------------------------------------------------------------------------
# 1. 对象设计合理性 AST 深度检测 (零外部依赖，直接使用 go/ast 分析)
# ------------------------------------------------------------------------------
log_step "1/6 运行【对象设计合理性 (AST Object Design)】检测..."

TMP_AST_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_AST_DIR"' EXIT

cat << 'EOF' > "$TMP_AST_DIR/main.go"
package main

import (
	"flag"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"strings"
)

type structStat struct {
	pos          token.Position
	fields       int
	embedded     []string
	hasCtx       bool
	valReceivers int
	ptrReceivers int
	methods      int
}

func main() {
	maxFields := flag.Int("max-fields", 12, "")
	maxMethods := flag.Int("max-methods", 15, "")
	maxIface := flag.Int("max-iface", 5, "")
	maxParams := flag.Int("max-params", 5, "")
	rootDir := flag.String("dir", ".", "")
	flag.Parse()

	fset := token.NewFileSet()
	structs := make(map[string]*structStat)
	var warnings []string
	var errors []string

	_ = filepath.WalkDir(*rootDir, func(path string, d os.DirEntry, err error) error {
		if err != nil {
			return nil
		}
		if d.IsDir() {
			name := d.Name()
			if name == "vendor" || name == ".git" || name == "testdata" || strings.HasPrefix(name, ".") && name != "." {
				return filepath.SkipDir
			}
			return nil
		}
		if !strings.HasSuffix(path, ".go") ||
			strings.HasSuffix(path, "_test.go") ||
			strings.HasSuffix(path, ".pb.go") ||
			strings.HasSuffix(path, ".gen.go") {
			return nil
		}

		file, err := parser.ParseFile(fset, path, nil, 0)
		if err != nil {
			return nil
		}
		pkgKey := filepath.Dir(path) + "::" + file.Name.Name

		for _, decl := range file.Decls {
			switch d := decl.(type) {
			case *ast.GenDecl:
				if d.Tok != token.TYPE {
					continue
				}
				for _, spec := range d.Specs {
					ts, ok := spec.(*ast.TypeSpec)
					if !ok {
						continue
					}
					switch t := ts.Type.(type) {
					case *ast.StructType:
						key := pkgKey + "." + ts.Name.Name
						st, exists := structs[key]
						if !exists {
							st = &structStat{}
							structs[key] = st
						}
						st.pos = fset.Position(ts.Pos())
						if t.Fields != nil {
							for _, f := range t.Fields.List {
								count := len(f.Names)
								if count == 0 {
									// 匿名嵌套字段 (Struct Embedding)
									embName := exprToString(f.Type)
									if !isAllowedEmbed(embName) {
										st.embedded = append(st.embedded, embName)
									}
									count = 1
								}
								st.fields += count
								if exprToString(f.Type) == "context.Context" {
									st.hasCtx = true
								}
							}
						}
					case *ast.InterfaceType:
						if t.Methods != nil && len(t.Methods.List) > *maxIface {
							pos := fset.Position(ts.Pos())
							errors = append(errors, fmt.Sprintf(
								"[肥胖接口 Interface Bloat] %s:%d 接口 %s 包含 %d 个方法 (阈值 %d)，违反接口隔离原则，建议拆分为更小的角色接口",
								pos.Filename, pos.Line, ts.Name.Name, len(t.Methods.List), *maxIface))
						}
					}
				}

			case *ast.FuncDecl:
				// 检查参数个数
				if d.Type.Params != nil {
					paramCount := 0
					for _, p := range d.Type.Params.List {
						if len(p.Names) == 0 {
							paramCount++
						} else {
							paramCount += len(p.Names)
						}
					}
					if paramCount > *maxParams {
						pos := fset.Position(d.Pos())
						warnings = append(warnings, fmt.Sprintf(
							"[参数过多 Long Parameter List] %s:%d 函数/方法 %s 有 %d 个参数 (阈值 %d)，建议封装为 Context/Options/Request 对象",
							pos.Filename, pos.Line, d.Name.Name, paramCount, *maxParams))
					}
				}

				// 统计结构体接收者与方法数
				if d.Recv != nil && len(d.Recv.List) > 0 {
					recvType := d.Recv.List[0].Type
					isPtr := false
					var typeName string
					if star, ok := recvType.(*ast.StarExpr); ok {
						isPtr = true
						typeName = exprToString(star.X)
					} else {
						typeName = exprToString(recvType)
					}
					// 去除泛型参数 [T]
					if idx := strings.IndexByte(typeName, '['); idx != -1 {
						typeName = typeName[:idx]
					}
					key := pkgKey + "." + typeName
					st, exists := structs[key]
					if !exists {
						st = &structStat{pos: fset.Position(d.Pos())}
						structs[key] = st
					}
					st.methods++
					if isPtr {
						st.ptrReceivers++
					} else {
						st.valReceivers++
					}
				}
			}
		}
		return nil
	})

	for key, st := range structs {
		parts := strings.Split(key, ".")
		name := parts[len(parts)-1]
		if st.fields > *maxFields {
			errors = append(errors, fmt.Sprintf(
				"[上帝对象 God Struct (字段膨胀)] %s:%d 结构体 %s 拥有 %d 个字段 (阈值 %d)，内聚度过低，建议按职责拆分子对象",
				st.pos.Filename, st.pos.Line, name, st.fields, *maxFields))
		}
		if st.methods > *maxMethods {
			errors = append(errors, fmt.Sprintf(
				"[上帝对象 God Struct (职责过重)] %s:%d 结构体 %s 挂载了 %d 个方法 (阈值 %d)，违反单一职责原则 (SRP)",
				st.pos.Filename, st.pos.Line, name, st.methods, *maxMethods))
		}
		if st.valReceivers > 0 && st.ptrReceivers > 0 {
			errors = append(errors, fmt.Sprintf(
				"[接收者语义分裂 Mixed Receivers] %s:%d 结构体 %s 混用了值接收者(%d个)与指针接收者(%d个)，请统一对象是值语义还是实体引用语义",
				st.pos.Filename, st.pos.Line, name, st.valReceivers, st.ptrReceivers))
		}
		if st.hasCtx {
			errors = append(errors, fmt.Sprintf(
				"[生命周期污染 Context in Struct] %s:%d 结构体 %s 内部字段存储了 context.Context，Context 应作为方法首参数传递",
				st.pos.Filename, st.pos.Line, name))
		}
		if len(st.embedded) > 0 {
			warnings = append(warnings, fmt.Sprintf(
				"[封装泄漏风险 Struct Embedding] %s:%d 结构体 %s 匿名嵌套了 [%s]，会将其所有导出方法暴露给外部，若非刻意代理请改用具名组合字段",
				st.pos.Filename, st.pos.Line, name, strings.Join(st.embedded, ", ")))
		}
	}

	for _, w := range warnings {
		fmt.Println("WARN:", w)
	}
	for _, e := range errors {
		fmt.Println("ERROR:", e)
	}
	if len(errors) > 0 {
		os.Exit(1)
	}
}

func exprToString(expr ast.Expr) string {
	switch t := expr.(type) {
	case *ast.Ident:
		return t.Name
	case *ast.SelectorExpr:
		return exprToString(t.X) + "." + t.Sel.Name
	case *ast.StarExpr:
		return "*" + exprToString(t.X)
	default:
		return ""
	}
}

func isAllowedEmbed(name string) bool {
	allowed := []string{"sync.Mutex", "sync.RWMutex", "sync.WaitGroup", "atomic.Value", "error"}
	clean := strings.TrimPrefix(name, "*")
	for _, a := range allowed {
		if clean == a || strings.HasSuffix(clean, "Unimplemented") {
			return true
		}
	}
	return false
}
EOF

if go run "$TMP_AST_DIR/main.go" \
    -dir="." \
    -max-fields="$MAX_STRUCT_FIELDS" \
    -max-methods="$MAX_STRUCT_METHODS" \
    -max-iface="$MAX_INTERFACE_METHODS" \
    -max-params="$MAX_FUNC_PARAMS"; then
    log_ok "AST 对象设计检查通过！"
else
    log_err "发现对象设计坏味道（见上方输出），请重构相关 Struct/Interface。"
fi

# ------------------------------------------------------------------------------
# 2. 依赖整洁度检查 (go mod tidy)
# ------------------------------------------------------------------------------
log_step "2/6 检查 go.mod / go.sum 依赖整洁度..."
if go mod tidy -diff; then
    log_ok "go.mod / go.sum 干净一致。"
else
    log_err "go.mod 或 go.sum 存在未清理的依赖差异，请执行 'go mod tidy'。"
fi

# ------------------------------------------------------------------------------
# 3. Google Go Style + 对象设计 Linter 检查 (golangci-lint)
# ------------------------------------------------------------------------------
log_step "3/6 运行 golangci-lint (Google Style + 对象设计规则)..."
if command -v golangci-lint >/dev/null 2>&1; then
    if [[ -f ".golangci.yml" || -f ".golangci.yaml" ]]; then
        if golangci-lint run "$TARGET_PKG"; then
            log_ok "golangci-lint 检查通过 (使用项目 .golangci.yml)。"
        else
            log_err "golangci-lint 检查未通过。"
        fi
    else
        # 若项目中还没有 .golangci.yml，则动态启用核心 Google 规范 + 对象设计检查器
        if golangci-lint run "$TARGET_PKG" \
            --disable-all \
            -E govet,errcheck,staticcheck,unused,ineffassign,gofmt,goimports,revive,errorlint,copyloopvar,nilerr,contextcheck,durationcheck,noctx,bodyclose,unconvert \
            -E interfacebloat,ireturn,recvcheck,containedctx; then
            log_ok "golangci-lint 默认 Google 规范与对象设计检查通过。"
        else
            log_err "golangci-lint 检查发现问题。"
        fi
    fi
else
    log_warn "未安装 golangci-lint，跳过此步（可运行 '$0 --install-tools' 安装）。"
fi

# ------------------------------------------------------------------------------
# 4. 架构分层与依赖方向检查 (arch-go)
# ------------------------------------------------------------------------------
log_step "4/6 检查架构分层与对象依赖边界 (arch-go)..."
if [[ -f "arch-go.yml" ]]; then
    if command -v arch-go >/dev/null 2>&1; then
        if arch-go; then
            log_ok "arch-go 架构依赖边界检查通过。"
        else
            log_err "arch-go 检测到跨层违规依赖或对象复杂度超标。"
        fi
    else
        log_warn "检测到 arch-go.yml 但未安装 arch-go（可运行 '$0 --install-tools' 安装）。"
    fi
else
    log_warn "项目根目录未配置 arch-go.yml，跳过分层架构守护检查。"
fi

# ------------------------------------------------------------------------------
# 5. 全程序死代码扫描 (deadcode) & 漏洞调用图扫描 (govulncheck)
# ------------------------------------------------------------------------------
log_step "5/6 运行全程序死代码 (deadcode) 与安全漏洞 (govulncheck) 扫描..."
if command -v deadcode >/dev/null 2>&1; then
    DEAD_OUT="$(deadcode "$TARGET_PKG" 2>&1 || true)"
    if [[ -z "$DEAD_OUT" ]]; then
        log_ok "未发现无调用的死函数 (deadcode)。"
    else
        echo "$DEAD_OUT"
        log_warn "发现以上从未被调用的导出/非导出函数，建议清理。"
    fi
else
    log_warn "未安装 deadcode，跳过死代码检查（可运行 '$0 --install-tools' 安装）。"
fi

if command -v govulncheck >/dev/null 2>&1; then
    if govulncheck "$TARGET_PKG"; then
        log_ok "govulncheck 漏洞调用链扫描通过。"
    else
        log_err "govulncheck 检测到代码中调用了存在已知安全漏洞的函数！"
    fi
else
    log_warn "未安装 govulncheck，跳过安全漏洞扫描（可运行 '$0 --install-tools' 安装）。"
fi

# ------------------------------------------------------------------------------
# 6. 并发竞争检测与乱序单元测试 (go test -race -shuffle=on)
# ------------------------------------------------------------------------------
log_step "6/6 运行并发竞争与乱序单元测试 (go test -race -shuffle=on)..."
if go test -race -shuffle=on "$TARGET_PKG"; then
    log_ok "所有单元测试通过且未检测到并发数据竞争 (Data Race)。"
else
    log_err "单元测试失败或检测到并发数据竞争！"
fi

# ------------------------------------------------------------------------------
# 汇总结果
# ------------------------------------------------------------------------------
echo -e "\n=============================================================================="
if [[ "$EXIT_CODE" -eq 0 ]]; then
    echo -e "${GREEN}🎉 所有代码质量与对象设计合理性检测全部通过！${NC}"
else
    echo -e "${RED}❌ 检测未通过，请根据上方 [FAIL] 提示修复代码或重构对象设计。${NC}"
fi
echo -e "=============================================================================="
exit "$EXIT_CODE"
